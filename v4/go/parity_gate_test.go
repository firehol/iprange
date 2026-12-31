package iprangedb

// Parity gate for the Go/Rust v4 SDK reconciliation ledger (SOW-0027
// milestone 1, overhauled 2026-08-30 per the closure review). The
// ledger (parity_manifest.tsv) records every material Rust public
// operation and its Go symbol, missing status, or deliberate absence;
// the raw Rust export inventory (parity_rust_public.tsv) is the
// regenerable appendix the gate consumes. This test enforces three
// directions against the compiled root-package surface (functions,
// methods, types, constants, and methods of aliased types):
//
//   - ledger against Go: a row with status present or remove-planned
//     requires the listed Go symbol to exist (as an operation or a
//     type/constant); missing/removed rows require the recorded
//     symbol, when one is set, to stay absent. Every exported Go
//     operation must be recorded in the ledger; every exported Go
//     type/constant must be recorded in the ledger or match an
//     inventory type. presence flips from missing to present only in
//     the commit that implements the operation.
//   - inventory operations against the ledger: every Rust public
//     operation in the inventory must be recorded in the ledger (any
//     status), so a newly missing Rust operation fails CI as
//     unrecorded. The ledger uses the exact inventory key, a
//     "same-name Rust method <name>" short key (owner pinned by the Go
//     symbol), or a "<module.rs> <function>" module key.
//   - inventory types against Go: every Rust public type in the
//     inventory must exist as an exported Go type or be listed in the
//     explicit divergence set below (recorded Go/Rust type-shape
//     differences).
//
// The removed off-contract Writer surface (SOW-0027 slice 2c) and the
// Rust C ABI binding layer (class c-abi rows) are recorded absences:
// a re-added sidecar-free mutation method or an unrecorded C-bound
// export fails CI until it is deliberately recorded.
//
// The ledger is the record; this test is the tripwire that keeps the
// record truthful across milestones.

import (
	"go/ast"
	"go/parser"
	"go/token"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// rootSymbols returns the public surface of the root package as a set
// of "Name" free functions, "Type.Method" methods, "TypeName" exported
// types, and "CONST_NAME" exported constants. Exported type aliases
// are followed one level into their target package (for example
// Cardinality129.Add defined in internal/format surfaces as the
// method Cardinality129.Add) so the complete compiled public surface
// is gated, not only the root-package declarations. Build tags are
// ignored (the root package surface is platform-neutral; the union is
// the API surface).
func rootSymbols(t *testing.T) (operations, types map[string]bool) {
	t.Helper()
	operations = make(map[string]bool)
	types = make(map[string]bool)
	// aliases maps one exported alias name to its target package directory
	// and target type name; the alias surface is compiled into the public
	// API, so the gate follows it one level into internal packages.
	aliases := map[string]struct{ dir, typeName string }{}
	dir := "."
	entries, err := os.ReadDir(dir)
	if err != nil {
		t.Fatal(err)
	}
	for _, entry := range entries {
		name := entry.Name()
		if !strings.HasSuffix(name, ".go") || strings.HasSuffix(name, "_test.go") {
			continue
		}
		fset := token.NewFileSet()
		file, err := parser.ParseFile(fset, filepath.Join(dir, name), nil, 0)
		if err != nil {
			t.Fatalf("parse %s: %v", name, err)
		}
		pkgOf := map[string]string{}
		for _, imp := range file.Imports {
			path := strings.Trim(imp.Path.Value, `"`)
			alias := path
			if imp.Name != nil {
				alias = imp.Name.Name
			} else if i := strings.LastIndexByte(path, '/'); i >= 0 {
				alias = path[i+1:]
			}
			pkgOf[alias] = path
		}
		for _, decl := range file.Decls {
			switch d := decl.(type) {
			case *ast.FuncDecl:
				if !d.Name.IsExported() {
					continue
				}
				if d.Recv == nil {
					operations[d.Name.Name] = true
					continue
				}
				recv := receiverType(d.Recv)
				if recv != "" {
					operations[recv+"."+d.Name.Name] = true
				}
			case *ast.GenDecl:
				if d.Tok != token.TYPE && d.Tok != token.CONST {
					continue
				}
				for _, spec := range d.Specs {
					switch sp := spec.(type) {
					case *ast.TypeSpec:
						if sp.Name.IsExported() {
							types[sp.Name.Name] = true
						}
						if sp.Assign.IsValid() {
							if sel, ok := sp.Type.(*ast.SelectorExpr); ok {
								if id, ok := sel.X.(*ast.Ident); ok {
									if path, ok := pkgOf[id.Name]; ok {
										aliases[sp.Name.Name] = struct{ dir, typeName string }{
											dir:      strings.TrimPrefix(path, "github.com/firehol/iprange/v4/go/"),
											typeName: sel.Sel.Name,
										}
									}
								}
							}
						}
					case *ast.ValueSpec:
						for _, name := range sp.Names {
							if name.IsExported() {
								types[name.Name] = true
							}
						}
					}
				}
			}
		}
	}
	// Follow exported aliases into their target package so methods on
	// aliased types (for example Cardinality129.Add defined in
	// internal/format) are visible to the gate as "Alias.Method".
	for alias, target := range aliases {
		pdir := filepath.Join(dir, target.dir)
		fset := token.NewFileSet()
		pentries, err := os.ReadDir(pdir)
		if err != nil {
			t.Fatalf("alias target %s: %v", target.dir, err)
		}
		for _, pent := range pentries {
			if !strings.HasSuffix(pent.Name(), ".go") || strings.HasSuffix(pent.Name(), "_test.go") {
				continue
			}
			pfile, err := parser.ParseFile(fset, filepath.Join(pdir, pent.Name()), nil, 0)
			if err != nil {
				t.Fatalf("parse %s: %v", filepath.Join(target.dir, pent.Name()), err)
			}
			for _, decl := range pfile.Decls {
				fd, ok := decl.(*ast.FuncDecl)
				if !ok || !fd.Name.IsExported() {
					continue
				}
				if receiverType(fd.Recv) == target.typeName {
					operations[alias+"."+fd.Name.Name] = true
				}
			}
		}
	}
	return operations, types
}

// receiverType extracts the exported type name of one method receiver.
func receiverType(fields *ast.FieldList) string {
	if fields == nil || len(fields.List) == 0 {
		return ""
	}
	expr := fields.List[0].Type
	for {
		switch e := expr.(type) {
		case *ast.StarExpr:
			expr = e.X
		case *ast.Ident:
			if e.IsExported() {
				return e.Name
			}
			return ""
		case *ast.IndexExpr:
			expr = e.X
		case *ast.IndexListExpr:
			expr = e.X
		default:
			return ""
		}
	}
}

// parityManifestRow is one parity ledger row.
type parityManifestRow struct {
	class    string
	rustRef  string
	goSymbol string
	status   string
	note     string
}

func loadParityManifest(t *testing.T) []parityManifestRow {
	t.Helper()
	data, err := os.ReadFile("parity_manifest.tsv")
	if err != nil {
		t.Fatal(err)
	}
	var rows []parityManifestRow
	for i, line := range strings.Split(string(data), "\n") {
		if i == 0 || strings.TrimSpace(line) == "" {
			continue
		}
		fields := strings.Split(line, "\t")
		if len(fields) != 5 {
			t.Fatalf("parity_manifest.tsv:%d: want 5 tab fields, got %d", i+1, len(fields))
		}
		rows = append(rows, parityManifestRow{
			class:    fields[0],
			rustRef:  fields[1],
			goSymbol: fields[2],
			status:   fields[3],
			note:     fields[4],
		})
	}
	return rows
}

func TestParityLedgerMatchesTheGoSurface(t *testing.T) {
	operations, typeSymbols := rootSymbols(t)
	rows := loadParityManifest(t)
	// The removed off-contract Writer surface must stay absent and the
	// normative LiveWriter surface is closed: every public method that
	// actually exists must be recorded in the ledger, so a new
	// unrecorded method fails CI until it is deliberately recorded.
	recordedSymbols := map[string]string{} // goSymbol -> rust_ref
	var failures []string
	present, missing := 0, 0
	missingRefs := map[string]string{} // rustRef -> note

	for _, row := range rows {
		sym := row.goSymbol
		if sym != "" {
			recordedSymbols[sym] = row.rustRef
		}
		switch row.status {
		case "present", "remove-planned":
			present++
			// The ledger records operations and types; a present row is
			// satisfied by either an exported operation or an exported
			// type/constant of the same name.
			if sym == "" || !(operations[sym] || typeSymbols[sym]) {
				failures = append(failures, "missing-required: "+row.class+" | "+row.rustRef+" | "+sym)
			}
		case "missing":
			missing++
			missingRefs[row.rustRef] = row.note
			if strings.TrimSpace(row.note) == "" {
				failures = append(failures, "missing-without-record: "+row.class+" | "+row.rustRef)
			}
			// A row flips from missing to present only in the commit
			// that implements the operation.
			if sym != "" && (operations[sym] || typeSymbols[sym]) {
				failures = append(failures, "unexpected-present: "+row.class+" | "+row.rustRef+" | "+sym+" | "+row.note)
			}
		case "removed":
			// Deliberate absence with evidence in the note (slice 2c
			// off-contract removals and the Rust C ABI binding layer):
			// the operation must stay absent, like a missing row, but it
			// is closed by decision rather than tracked as
			// required-missing work.
			if strings.TrimSpace(row.note) == "" {
				failures = append(failures, "removed-without-record: "+row.class+" | "+row.rustRef)
			}
			if sym != "" && (operations[sym] || typeSymbols[sym]) {
				failures = append(failures, "unexpected-present: "+row.class+" | "+row.rustRef+" | "+sym+" | "+row.note)
			}
		default:
			t.Fatalf("parity_manifest.tsv: unknown status %q for %s", row.status, row.rustRef)
		}
	}

	// Every exported root symbol (free function or method on an
	// exported type, including methods of exported aliased types) must
	// be recorded in the ledger: the full Go surface is closed, so a
	// new public symbol fails CI until it is deliberately recorded with
	// its Rust counterpart (or marked as a Go-surface convenience with
	// rust_ref "-").
	for sym := range operations {
		if _, recorded := recordedSymbols[sym]; !recorded {
			failures = append(failures, "unrecorded-symbol: "+sym)
		}
	}

	// Required-missing enforcement: the ledger may keep an operation
	// missing only while it stays on the recorded closure-required
	// list, and every listed item must remain visible in the ledger.
	// Implementing an item flips its row to present and shrinks the
	// list in the same commit.
	requiredMissing := map[string]string{
		"ImmutableMembershipSource::next_range": "Rust SDK extension awaiting a Go counterpart",
		"ImmutableReader::membership_cursor_v4": "Rust SDK extension awaiting a Go counterpart",
		"ImmutableReader::membership_cursor_v6": "Rust SDK extension awaiting a Go counterpart",
		"LiveReader::membership_cursor_v4":      "Rust SDK extension awaiting a Go counterpart",
		"LiveReader::membership_cursor_v6":      "Rust SDK extension awaiting a Go counterpart",
		"MembershipCursorV4::next_range":        "Rust SDK extension awaiting a Go counterpart",
		"MembershipCursorV4::seek":              "Rust SDK extension awaiting a Go counterpart",
		"MembershipCursorV6::next_range":        "Rust SDK extension awaiting a Go counterpart",
		"MembershipCursorV6::seek":              "Rust SDK extension awaiting a Go counterpart",
		"PAGE_SIZE":                             "Rust SDK extension awaiting a Go counterpart",
		"create_immutable_direct_v4":            "Rust SDK extension awaiting a Go counterpart",
		"create_immutable_direct_v6":            "Rust SDK extension awaiting a Go counterpart",
		"create_immutable_feed_v4_filtered":     "Rust SDK extension awaiting a Go counterpart",
		"create_immutable_feed_v6_filtered":     "Rust SDK extension awaiting a Go counterpart",
		"create_immutable_membership_v4":        "Rust SDK extension awaiting a Go counterpart",
		"create_immutable_membership_v6":        "Rust SDK extension awaiting a Go counterpart",
		"private_build":                         "Rust SDK extension awaiting a Go counterpart",
		"private_build direct_v4":               "Rust SDK extension awaiting a Go counterpart",
		"private_build feed_v4":                 "Rust SDK extension awaiting a Go counterpart",
		"relocate_live_registration":            "Rust SDK extension awaiting a Go counterpart",
		"normalize_ranges_v4":                   "Rust SDK extension awaiting a Go counterpart",
		"normalize_ranges_v6":                   "Rust SDK extension awaiting a Go counterpart",
		"LiveReader::open_random_access":        "Rust SDK extension awaiting a Go counterpart",
		"LiveWriter::open_random_access":        "Rust SDK extension awaiting a Go counterpart",

		"CancellationToken::from_poll":                       "Rust async poll integration is not portable to Go; the nil token is the uncancellable form (recorded divergence)",
		"scratch_maintenance remove_checkpointed_scratch":    "public scratch-removal export; the internal machine exists in internal/recovery",
		"binary-format-v4.md:3155+ version-matched worker":   "worker containment implemented (m5 slice E + regression 2026-08-29 fail-closed) as an internal routing mechanism with no root symbol; the row stays missing-by-symbol with the implementation evidence in its note",
		"publication/security/apple.rs filesec creator-only": "darwin creator-only publication machine is internal (implemented and proven in the authorized arm64 round)",
		"output_protection_holds":                            "Rust CLI-output proof-only observer (sol round-6/7); the Go twin is the internal security.CreatorOnlyCommitment authority — no Go root symbol by design",
		"secure_output_file":                                 "Rust CLI-output applying authority export (sol round-6/7); the Go twin is the internal security.SecureCreatorOnly — no Go root symbol by design",
	}
	for ref, note := range requiredMissing {
		if _, listed := missingRefs[ref]; !listed {
			failures = append(failures, "required-missing-not-listed: "+ref+" ("+note+")")
		}
	}
	for ref := range missingRefs {
		if _, allowed := requiredMissing[ref]; !allowed {
			failures = append(failures, "unplanned-missing: "+ref)
		}
	}

	t.Logf("parity ledger: %d present, %d required-missing, %d rows", present, missing, len(rows))
	if len(failures) > 0 {
		t.Errorf("parity ledger drifted from the compiled surface (%d):\n%s", len(failures), strings.Join(failures, "\n"))
	}
}

// ---------------------------------------------------------------------
// Rust export inventory consumption (overhaul 2026-08-30).

// inventoryRow is one raw Rust public export (parity_rust_public.tsv):
// class is the owning module path, type name, or lib-reexport; ref is
// the export name (or Type::method).
type inventoryRow struct {
	class string
	ref   string
}

// loadRustInventory reads the regenerable Rust export appendix.
func loadRustInventory(t *testing.T) []inventoryRow {
	t.Helper()
	data, err := os.ReadFile("parity_rust_public.tsv")
	if err != nil {
		t.Fatal(err)
	}
	var rows []inventoryRow
	for i, line := range strings.Split(string(data), "\n") {
		if strings.TrimSpace(line) == "" {
			continue
		}
		fields := strings.Split(line, "\t")
		if len(fields) != 2 {
			t.Fatalf("parity_rust_public.tsv:%d: want 2 tab fields, got %d", i+1, len(fields))
		}
		rows = append(rows, inventoryRow{class: fields[0], ref: fields[1]})
	}
	return rows
}

// isExportedTypeName reports a PascalCase export name (a Rust type or
// Go type, as opposed to a snake_case function).
func isExportedTypeName(name string) bool {
	if name == "" {
		return false
	}
	first := name[0]
	return first >= 'A' && first <= 'Z'
}

// inventoryOperation reports one inventory row describes an operation
// (free function or method) rather than a type: file-class rows are
// functions, "::" rows are methods, and lib-reexport snake_case rows
// are re-exported functions.
func (inv inventoryRow) inventoryOperation() bool {
	if strings.Contains(inv.ref, "::") {
		return true
	}
	if strings.HasSuffix(inv.class, ".rs") {
		return true
	}
	return inv.class == "lib-reexport" && !isExportedTypeName(inv.ref)
}

// rustRefKey normalizes one manifest rust_ref to its canonical export
// name: strips the lib-reexport prefix, the "module name" prefix of
// "module operation" pairs, and the "same-name Rust method " wording
// (returns "", meaning no inventory counterpart, for ledger-only rows
// such as spec markers and go-surface conveniences).
func rustRefKey(ref string) string {
	ref = strings.TrimSpace(ref)
	if ref == "" || ref == "-" || strings.HasPrefix(ref, "(") ||
		strings.HasPrefix(ref, "binary-format") || strings.HasPrefix(ref, "spec:") {
		return ""
	}
	if rest, ok := strings.CutPrefix(ref, "lib-reexport "); ok {
		return strings.TrimSpace(rest)
	}
	if rest, ok := strings.CutPrefix(ref, "same-name Rust method "); ok {
		return strings.TrimSpace(rest)
	}
	if strings.Contains(ref, " ") {
		first, rest, _ := strings.Cut(ref, " ")
		first = strings.TrimSpace(first)
		rest = strings.TrimSpace(rest)
		// "module operation" pairs (snapshot.rs snapshot_to,
		// scratch_maintenance remove_abandoned_scratch, apple.rs
		// filesec creator-only): the operation name is the last token.
		if !strings.Contains(first, "::") {
			return rest
		}
	}
	return ref
}

// goSymbolRustKeys derives the canonical Rust export names a Go symbol
// could implement: "FnName" -> snake_case(FnName); "Type.Method" ->
// "Type::method" and the short method name (snake_cased with acronym
// runs, so NetworkEnrichmentV1CursorV4 -> network_enrichment_v1_cursor_v4).
func goSymbolRustKeys(symbol string) []string {
	if symbol == "" {
		return nil
	}
	if owner, method, ok := strings.Cut(symbol, "."); ok {
		methodKey := snakeCase(method)
		return []string{owner + "::" + methodKey, methodKey}
	}
	return []string{snakeCase(symbol)}
}

// snakeCase converts an exported Go identifier to its Rust snake_case
// counterpart (SnapshotTo -> snapshot_to, IPv4Inclusive -> ipv4_inclusive
// by acronym run).
func snakeCase(s string) string {
	var out strings.Builder
	runes := []rune(s)
	for i, r := range runes {
		if r >= 'A' && r <= 'Z' {
			nextLower := i+1 < len(runes) && runes[i+1] >= 'a' && runes[i+1] <= 'z'
			prevLower := i > 0 && runes[i-1] >= 'a' && runes[i-1] <= 'z'
			if out.Len() > 0 && (nextLower || prevLower) {
				out.WriteByte('_')
			}
			out.WriteRune(r - 'A' + 'a')
		} else {
			out.WriteRune(r)
		}
	}
	return out.String()
}

// operationCoveredBy reports one manifest row records one inventory
// operation: the normalized rust_ref matches, or the row's Go symbol
// (in its snake_case function form or Type::method form) implements it.
func operationCoveredBy(row parityManifestRow, inv inventoryRow) bool {
	if row.rustRef != "" {
		switch key := rustRefKey(row.rustRef); {
		case key == inv.ref:
			return true
		case strings.Contains(inv.ref, "::") && key == methodOf(inv.ref):
			// Short "same-name Rust method" keys match the method
			// portion; the owner is pinned by the Go symbol below.
			if row.goSymbol != "" {
				if owner, _, ok := strings.Cut(row.goSymbol, "."); ok {
					if owner == ownerOf(inv.ref) {
						return true
					}
				}
			}
		}
	}
	for _, key := range goSymbolRustKeys(row.goSymbol) {
		if key == inv.ref {
			return true
		}
		if strings.Contains(inv.ref, "::") {
			invOwner, invMethod := ownerOf(inv.ref), methodOf(inv.ref)
			if key == invMethod {
				if owner, _, ok := strings.Cut(row.goSymbol, "."); ok && owner == invOwner {
					return true
				}
			}
		}
	}
	return false
}

// ownerOf returns the type name of one Type::method export.
func ownerOf(ref string) string {
	owner, _, _ := strings.Cut(ref, "::")
	return owner
}

// methodOf returns the method name of one Type::method export.
func methodOf(ref string) string {
	_, method, _ := strings.Cut(ref, "::")
	return method
}

// rustTypeDivergence lists inventory types that deliberately have no
// exported Go type of the same name; the note records the Go shape.
// Every entry names the exact Go adaptation so the recorded divergence
// is machine-checkable against the surface (Direction C requires the
// named Go types to exist in the ledger).
var rustTypeDivergence = map[string]string{
	"ImmutableBuildBudget":      "Rust alias of ImmutableFeedBudget. Go uses its existing feed build API.",
	"ImmutableBuildOutcome":     "Rust alias of ImmutableFeedOutcome. Go uses its existing feed build API.",
	"ImmutableBuildReport":      "Rust alias of ImmutableFeedReport. Go uses its existing feed build API.",
	"ImmutableBuildResult":      "Rust alias of ImmutableFeedResult. Go uses its existing feed build API.",
	"ImmutableInputOrder":       "Go has no public immutable ordering selector.",
	"ImmutableMembershipRange":  "Go has no public immutable membership build range.",
	"ImmutableMembershipSource": "Go has no public immutable membership build source.",
	"MembershipCursorV4":        "Go uses internal reader.MembershipRangeCursor4.",
	"MembershipCursorV6":        "Go uses internal reader.MembershipRangeCursor6.",
	"MembershipRange":           "Go uses internal reader.MembershipRange4 and MembershipRange6.",
	"PAGE_SIZE":                 "Internal format.PageSize defines the Go wire page size.",

	"MembershipCache":           "Only Rust offers writer-owned slots. Go reconstructs a persistent reverse tree in the draft.",
	"Result":                    "no Go equivalent: Go functions return (value, error) pairs",
	"Ipv4Key":                   "Go uses IPv4 (uint32 alias) / IPv6 key structs named IPv4/IPv6",
	"Ipv6Key":                   "Go uses IPv4 (uint32 alias) / IPv6 key structs named IPv4/IPv6",
	"DirectTransaction":         "Go names the direct transaction LiveDirectTransaction (live_writer_public.go)",
	"FirstSeenRemovalSink":      "Go family-specializes the sink as FirstSeenRemoval4Sink / FirstSeenRemoval6Sink",
	"Reader":                    "Rust C ABI binding type (c_abi_support/reader.rs); the Go SDK uses ImmutableReader / LiveReader natively",
	"TransactionBudget":         "Go names the live-writer budget PageBudget (live_writer_public.go)",
	"FeedRangeSourceV6":         "Go names the named-feed range source FeedRangeCursorV6 (and V4); sources are cursor types",
	"FirstSeenRemoval":          "Go family-specializes the removal as FirstSeenRemoval4 / FirstSeenRemoval6",
	"CardinalityOverflow":       "Go reports the overflow as the exported error value ErrCardinalityOverflow (no public type)",
	"NetworkEnrichmentV1Range":  "Go family-specializes the value as NetworkEnrichmentV1RangeV4 / NetworkEnrichmentV1RangeV6",
	"DirectRange":               "Go family-specializes the range value as DirectRangeV4 / DirectRangeV6",
	"DirectRangeSourceV4":       "Go models the direct source as the cursor DirectCursorV4 plus the DirectRangesV4 stream facade (and V6)",
	"AlgebraSetOutcome":         "Go does not export an outcome enum; algebra results expose CleanupState and typed reports",
	"CloseResult":               "Go names the results ReaderCloseResult / LiveCloseResult",
	"ImmutableFeedOutcome":      "Go does not export an outcome enum; CreateImmutableFeedV4/V6 return an error and a report",
	"CommitCleanupArtifact":     "Go names the artifact LiveCommitCleanupArtifact (and the ledger LiveCommitCleanupArtifacts)",
	"MAX_METADATA_UNCOMPRESSED": "Go names the constant MaxMetadataUncompressed (types.go)",
	"SnapshotOutcome":           "Go does not export an outcome enum; SnapshotTo returns an error and a report",
	"PreparedWorkflow":          "Go names the prepared workflow handle FinishedWorkflow (feed_workflow_public.go)",
	"AbortResult":               "Go names the result LiveAbortResult",
	"Writer":                    "Rust C ABI binding type (c_abi_support/writer.rs); the Go SDK uses LiveWriter natively",
	"AddressRange":              "Go family-specializes the range as AddressRange4 / AddressRange6",
	"MembershipAggregateSink":   "Go delivers aggregation through the Aggregate callback yields; no sink object",
	"PreparedHistoryProjection": "Go names the prepared projection handle FinishedHistoryProjection (history_projection_public.go)",
	"RangeSource":               "Go family-specializes the source as RangeSource4 / RangeSource6",
	"MatchingFeedSink":          "Go delivers matching through the MatchingFeedsV4/V6 callback yields; no sink object",
	"CommitDurability":          "Go records the durability state inside LiveCommitResult (Commit* outcome fields); no standalone enum",
	"DirectRangeSourceV6":       "Go models the direct source as the cursor DirectCursorV6 plus the DirectRangesV6 stream facade",
	"FeedRangeSourceV4":         "Go names the named-feed range source FeedRangeCursorV4 (and V6); sources are cursor types",
	"DirectJoinSink":            "Go delivers joins through the JoinDirect callback yields; no sink object",
	"CommitCleanupArtifacts":    "Go names the ledger LiveCommitCleanupArtifacts (and the artifact LiveCommitCleanupArtifact)",
	"SliceSource":               "Go accepts plain Go slices directly as inputs; no source adapter type",
	"MembershipJoinSink":        "Go delivers joins through the JoinMembership callback yields; no sink object",
	"PublicationProblem":        "Go has no public problem type; CLI problem objects are built from SDK errors",
	"WorkerAvailability":        "module-only public type (validation.rs); Go exposes worker availability only through the CLI-local system.describe fault_worker probe",
}

// inventoryTypes returns the set of Rust public type names (lib-reexport
// PascalCase rows and the owners of type-class method rows).
func inventoryTypes(rows []inventoryRow) map[string]bool {
	types := make(map[string]bool)
	for _, inv := range rows {
		if inv.class == "lib-reexport" && isExportedTypeName(inv.ref) {
			types[inv.ref] = true
			continue
		}
		if strings.Contains(inv.ref, "::") {
			types[ownerOf(inv.ref)] = true
		}
	}
	return types
}

func TestParityRustInventoryIsFullyRecorded(t *testing.T) {
	_, types := rootSymbols(t)
	rows := loadParityManifest(t)
	inventory := loadRustInventory(t)
	inventoryTypeSet := inventoryTypes(inventory)

	// Classification sanity: the inventory has no brace fragments and
	// every row is either an operation or a type.
	for _, inv := range inventory {
		if strings.ContainsAny(inv.ref, "{}") {
			t.Errorf("inventory brace fragment: %s %s", inv.class, inv.ref)
		}
		if !inv.inventoryOperation() && !isExportedTypeName(inv.ref) && !strings.Contains(inv.ref, "::") {
			t.Errorf("inventory row is neither operation nor type: %s %s", inv.class, inv.ref)
		}
	}

	var failures []string

	// Direction A: every inventory operation must be recorded in the
	// ledger (a newly missing Rust operation fails CI as unrecorded).
	operationRows := 0
	for _, inv := range inventory {
		if !inv.inventoryOperation() {
			continue
		}
		operationRows++
		covered := false
		for _, row := range rows {
			if operationCoveredBy(row, inv) {
				covered = true
				break
			}
		}
		if !covered {
			failures = append(failures, "inventory-operation-unrecorded: "+inv.class+" | "+inv.ref)
		}
	}

	// Direction B: every inventory type must exist as an exported Go
	// type or be a recorded divergence.
	for name := range inventoryTypeSet {
		if types[name] {
			continue
		}
		if _, diverges := rustTypeDivergence[name]; diverges {
			continue
		}
		failures = append(failures, "inventory-type-missing: "+name)
	}

	// Direction C: every exported Go type and constant must be recorded
	// in the ledger (go-surface class for Go-adapted shapes) or match an
	// inventory type. The ledger records them as class go-surface rows
	// with rust_ref "-" exactly like the convenience functions.
	ledgerTypes := map[string]bool{}
	for _, row := range rows {
		if row.goSymbol != "" && !strings.Contains(row.goSymbol, ".") && isExportedTypeName(row.goSymbol) {
			ledgerTypes[row.goSymbol] = true
		}
	}
	for sym := range types {
		if inventoryTypeSet[sym] || ledgerTypes[sym] {
			continue
		}
		failures = append(failures, "unrecorded-type: "+sym)
	}

	t.Logf("rust inventory: %d rows, %d operations, %d types", len(inventory), operationRows, len(types))
	if len(failures) > 0 {
		t.Errorf("rust inventory drifted from the Go surface (%d):\n%s", len(failures), strings.Join(failures, "\n"))
	}
}

// rustSourceExportsRecorded names the public lib.rs exports that were
// already published when this drift check was added. A name added after
// this list fails the test until the inventory and ledger record it.
var rustSourceExportsRecorded = map[string]bool{
	"c_abi_support": true,
	"cardinality":   true,
	"error":         true,
	"file_identity": true,
	"identity":      true,
	"sidecar_path":  true,
	"key":           true,
	"publication":   true,
	"recovery":      true,
	"snapshot":      true,
	"validation":    true,
}

// publicItemName extracts the declared name of one top-level public
// item whose keyword is not use/mod: `pub fn NAME`, `pub struct NAME`,
// `pub enum NAME`, `pub trait NAME`, `pub const NAME`/`pub const NAME:
// T`, `pub static NAME`, `pub type NAME`, and the `pub unsafe`
// variants of fn/const/static. Returns ok=false when the chunk is not
// a recognized public item — the caller then fails closed, because an
// unrecognized `pub`-prefixed declaration is exactly the surface-drift
// this gate exists to catch (sol round-13 P2).
func publicItemName(chunk string) (string, bool) {
	isIdent := func(s string) bool {
		if s == "" {
			return false
		}
		for k := 0; k < len(s); k++ {
			c := s[k]
			if c == '_' || (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (k > 0 && c >= '0' && c <= '9') {
				continue
			}
			return false
		}
		return true
	}
	fields := strings.Fields(chunk)
	if len(fields) < 3 || fields[0] != "pub" {
		return "", false
	}
	i := 1
	if fields[i] == "unsafe" && i+1 < len(fields) {
		i++
	}
	switch fields[i] {
	case "fn", "struct", "enum", "trait", "const", "static", "type":
	default:
		return "", false
	}
	name := strings.TrimSuffix(fields[i+1], ";")
	if colon := strings.Index(name, ":"); colon >= 0 {
		name = name[:colon] // `pub const NAME: TYPE = ...`
	}
	if angle := strings.Index(name, "<"); angle >= 0 {
		name = name[:angle] // `pub struct NAME<T>`
	}
	if !isIdent(name) {
		return "", false
	}
	return name, true
}

// exportNamesOf extracts every public name one COMPLETE lib.rs export
// declaration publishes and reports whether the declaration's syntax
// was handled. A grouped re-export (“pub use path::{a, b as c}“)
// carries one name per group member, the alias when “as“ renames it.
// Wildcard stars and braces without a closing brace are unhandled —
// the caller fails closed on them instead of skipping. The caller
// passes declarations WITHOUT their terminating semicolon (it chunks
// on semicolons); inline “pub mod“ blocks carrying braces are
// unhandled for the same reason.
func exportNamesOf(declaration string) ([]string, bool) {
	declaration = strings.TrimSpace(declaration)
	var prefix string
	switch {
	case strings.HasPrefix(declaration, "pub use "):
		prefix = "pub use "
	case strings.HasPrefix(declaration, "pub mod "):
		prefix = "pub mod "
	default:
		return nil, true // not an export declaration; nothing to extract
	}
	single := func(name string) string {
		if space := strings.LastIndex(name, " "); space >= 0 {
			name = name[space+1:]
		}
		if colon := strings.LastIndex(name, "::"); colon >= 0 {
			name = name[colon+2:]
		}
		return name
	}
	if open := strings.Index(declaration, "{"); open >= 0 {
		if strings.HasPrefix(declaration, "pub mod ") {
			return nil, false // an inline module block is not an export group
		}
		close := strings.LastIndex(declaration, "}")
		if close < open {
			return nil, false
		}
		var names []string
		for _, part := range strings.Split(declaration[open+1:close], ",") {
			name := strings.TrimSpace(part)
			if as := strings.LastIndex(name, " as "); as >= 0 {
				name = strings.TrimSpace(name[as+len(" as "):])
			}
			if name == "" {
				continue // a trailing comma is legal Rust formatting
			}
			if name == "*" {
				return nil, false
			}
			names = append(names, name)
		}
		return names, true
	}
	name := single(strings.TrimSpace(strings.TrimPrefix(declaration, prefix)))
	if name != "" && name != "*" {
		return []string{name}, true
	}
	return nil, name == ""
}

// stripLexicalNoise removes comments and literal contents from the
// source in ONE context-aware scan (sol rounds 9-13: line comments
// gluing declarations; block comments as whitespace; lexical context
// for comment openers; and the round-13 classes — character literals
// like '"' whose quote must not open a string, and raw strings
// r"..." / r#"..."# that do not interpret backslash escapes).
// Comments and string contents become single spaces; code text is
// preserved. Lifetimes stay code (an apostrophe not closing a short
// literal is a lifetime, never a literal opener). An unterminated
// block comment or string leaves a marker the walker fails closed on.
func stripLexicalNoise(source string) string {
	const (
		stCode = iota
		stLine
		stBlock
		stString
	)
	var out strings.Builder
	state, depth := stCode, 0
	isIdent := func(c byte) bool {
		return c == '_' || (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9')
	}
	for i := 0; i < len(source); i++ {
		c := source[i]
		switch state {
		case stCode:
			switch {
			case c == '/' && i+1 < len(source) && source[i+1] == '/':
				state = stLine
				i++
				out.WriteByte(' ')
			case c == '/' && i+1 < len(source) && source[i+1] == '*':
				state, depth = stBlock, 1
				i++
				out.WriteByte(' ')
			case c == 'r' || c == 'b':
				// Raw and byte string openers: r"..." / r#"..."# /
				// br##"..."## / b"..." / b'...'. Raw strings have no
				// escapes; byte strings behave like strings.
				j := i
				if j < len(source) && source[j] == 'b' {
					j++
				}
				if j < len(source) && source[j] == 'r' {
					j++
					hashes := 0
					for j < len(source) && source[j] == '#' {
						hashes++
						j++
					}
					if j < len(source) && source[j] == '"' {
						// raw string: close at '"' + hashes '#'
						close := "\"" + strings.Repeat("#", hashes)
						end := strings.Index(source[j+1:], close)
						if end < 0 {
							out.WriteString(" \"UNTERMINATED")
							return out.String()
						}
						// Land on the LAST character of the close so the
						// loop's increment resumes after it; one short
						// re-processes the closing quote as code (found by
						// the round-13 detector before commit).
						i = j + end + len(close)
						out.WriteByte(' ')
						continue
					}
				} else if j < len(source) && (source[j] == '"' || source[j] == '\'') {
					// byte string / byte char: byte strings behave
					// like strings; byte chars like chars (below).
					if source[j] == '"' {
						i = j
						state = stString
						out.WriteByte(' ')
						continue
					}
					i = j - 1 // fall through to the char-literal rule
				}
				out.WriteByte(c)
			case c == '"':
				state = stString
				out.WriteByte(' ')
			case c == '\'':
				// A character literal is short and closes soon; an
				// apostrophe that does not is a lifetime, which is
				// code. Scan ahead for the closing quote within one
				// literal's worth of characters.
				k := i + 1
				if k < len(source) && source[k] == '\\' {
					k += 2
					for k < len(source) && isIdent(source[k]) {
						k++ // \u{...}: consume the escape word
						if source[k-1] == '}' {
							break
						}
					}
				} else if k < len(source) {
					k++
				}
				if k < len(source) && source[k] == '\'' && k-i <= 12 {
					i = k
					out.WriteByte(' ')
				} else {
					out.WriteByte(c) // lifetime: ordinary code
				}
			default:
				out.WriteByte(c)
			}
		case stLine:
			if c == '\n' {
				state = stCode
				out.WriteByte('\n')
			}
		case stBlock:
			if c == '/' && i+1 < len(source) && source[i+1] == '*' {
				depth++
				i++
			} else if c == '*' && i+1 < len(source) && source[i+1] == '/' {
				depth--
				i++
				if depth == 0 {
					state = stCode
				}
			}
		case stString:
			if c == '\\' {
				i++
			} else if c == '"' {
				state = stCode
			}
		}
	}
	if state == stBlock {
		out.WriteString(" /*")
	} else if state == stString {
		out.WriteString(" \"UNTERMINATED")
	}
	return out.String()
}

// publicMarkers are the top-level public-declaration keywords the
// walker recognizes; "pub unsafe" is listed separately because it
// never introduces an item on its own.
var publicMarkers = []string{
	"pub use ", "pub mod ", "pub fn ", "pub struct ", "pub enum ",
	"pub trait ", "pub const ", "pub static ", "pub type ", "pub unsafe ",
}

// exportNamesIn walks the COMPLETE export declarations of a lib.rs
// source. Block comments are removed first (they are lexical
// whitespace), then line comments are stripped — a trailing “// note“
// must not glue two declarations into one chunk — and the text is
// chunked on every semicolon, so a commented export and the
// declaration after it, or two declarations sharing one physical
// line, are each examined on their own. Any chunk that does not
// itself start with “pub use“/“pub mod“ but contains one anyway is
// reported as unhandled (an export glued inside a larger chunk), as
// is any export declaration whose syntax the walker cannot parse: the
// gate fails closed instead of silently skipping.
func exportNamesIn(source string) (names, unhandled []string) {
	source = stripLexicalNoise(source)
	var pending strings.Builder
	flush := func(chunk string) {
		// Whitespace normalization first: Rust keywords may be
		// separated by tabs or other whitespace (sol round-10 P2 — a
		// literal tab between "pub" and "use" bypassed the literal
		// prefix check), and export names never contain significant
		// spaces beyond the " as " alias separator this walker parses.
		chunk = strings.Join(strings.Fields(chunk), " ")
		// A comment remnant the lexer could not balance (an
		// unterminated block comment leaves "/*"; a stray "*/" means
		// text survived stripping that was never code): fail closed.
		if strings.Contains(chunk, "/*") || strings.Contains(chunk, "*/") {
			unhandled = append(unhandled, chunk)
			return
		}
		// Leading attributes (#[doc(hidden)], #[path = "..."]) belong
		// to the declaration they precede: strip them, bracket-matched,
		// before the export-prefix check. An unterminated attribute is
		// unhandled, not silence.
		for strings.HasPrefix(chunk, "#[") {
			depth, end := 0, -1
			for i := 0; i < len(chunk); i++ {
				switch chunk[i] {
				case '[':
					depth++
				case ']':
					depth--
					if depth == 0 {
						end = i
					}
				}
				if end >= 0 {
					break
				}
			}
			if end < 0 {
				unhandled = append(unhandled, chunk)
				return
			}
			chunk = strings.TrimSpace(chunk[end+1:])
		}
		if chunk == "" {
			return
		}
		exportPrefix := strings.HasPrefix(chunk, "pub use ") ||
			strings.HasPrefix(chunk, "pub mod ")
		// A chunk may carry exactly ONE public declaration. Semicolon
		// chunking cannot split brace-delimited items, so a forwarding
		// function body followed by an export group, or a function
		// followed by a struct, arrives as one chunk (sol round-14
		// P2): accepting the first name would conceal the rest, so any
		// chunk with more than one public marker — or one marker not
		// at the start — is refused whole, before any name is
		// accepted.
		markerCount := 0
		leading := false
		for _, marker := range publicMarkers {
			markerCount += strings.Count(chunk, marker)
			if strings.HasPrefix(chunk, marker) {
				leading = true
			}
		}
		if markerCount > 1 || (markerCount == 1 && !leading) {
			unhandled = append(unhandled, chunk)
			return
		}
		// Any other top-level `pub <keyword>` item is part of the
		// crate's public surface too (sol round-13 P2: a pub struct
		// passed silently). Recognized item keywords contribute their
		// declared name to the inventory check; a `pub`-prefixed chunk
		// matching no keyword fails closed. Crate-local visibility
		// modifiers (pub(crate), pub(super), pub(in ...)) are not the
		// public surface and pass as ordinary code.
		if !exportPrefix && strings.HasPrefix(chunk, "pub ") {
			if keyword, ok := publicItemName(chunk); ok {
				names = append(names, keyword)
				return
			}
			if strings.HasPrefix(chunk, "pub(crate) ") ||
				strings.HasPrefix(chunk, "pub(super) ") ||
				strings.HasPrefix(chunk, "pub(in ") {
				return // crate-local visibility: not a public export
			}
			unhandled = append(unhandled, chunk)
			return
		}
		found, ok := exportNamesOf(chunk)
		if ok {
			names = append(names, found...)
		} else {
			unhandled = append(unhandled, chunk)
		}
	}
	for _, line := range strings.Split(source, "\n") {
		// Line comments were already removed by the lexer with full
		// lexical context; no per-line stripping remains.
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		if pending.Len() > 0 {
			pending.WriteString(" ")
		}
		pending.WriteString(line)
		for {
			text := pending.String()
			semicolon := strings.Index(text, ";")
			if semicolon < 0 {
				break
			}
			flush(text[:semicolon])
			pending.Reset()
			pending.WriteString(strings.TrimSpace(text[semicolon+1:]))
		}
	}
	if rest := strings.TrimSpace(pending.String()); rest != "" {
		unhandled = append(unhandled, rest) // unterminated: fail closed
	}
	return names, unhandled
}

// TestGroupedExportDeclarationsYieldTheirNames is the detector for the
// extraction above: a grouped re-export must yield every name in the
// group (the alias for “as“ members), in the single-line form AND
// the multiline form the repository itself uses, because the round-7
// finding was a grouped declaration the scan skipped and the round-8
// finding was the same escape for the multiline spelling. Malformed
// and wildcard declarations must report unhandled so the gate fails
// closed.
func TestGroupedExportDeclarationsYieldTheirNames(t *testing.T) {
	names, unhandled := exportNamesIn(strings.Join([]string{
		"pub use publication::security::{output_protection_holds, secure_output_file};",
	}, "\n"))
	want := []string{"output_protection_holds", "secure_output_file"}
	if len(unhandled) != 0 || len(names) != len(want) {
		t.Fatalf("grouped export yielded %v (unhandled %v), want %v", names, unhandled, want)
	}
	for i := range want {
		if names[i] != want[i] {
			t.Fatalf("grouped export yielded %v, want %v", names, want)
		}
	}
	multiline, unhandled := exportNamesIn(strings.Join([]string{
		"pub use commit_resolution::{",
		"    CommitOutcome, CommitResolution as Resolved,",
		"    InterruptedOutcome,",
		"};",
	}, "\n"))
	if len(unhandled) != 0 || len(multiline) != 3 ||
		multiline[0] != "CommitOutcome" || multiline[1] != "Resolved" || multiline[2] != "InterruptedOutcome" {
		t.Fatalf("multiline group yielded %v (unhandled %v)", multiline, unhandled)
	}
	if _, unhandled := exportNamesIn("pub use example::*;"); len(unhandled) != 1 {
		t.Fatalf("wildcard export must be unhandled, got %v", unhandled)
	}
	if _, unhandled := exportNamesIn(strings.Join([]string{
		"pub use example::{",
		"    Alpha,",
	}, "\n")); len(unhandled) != 1 {
		t.Fatalf("unterminated group must be unhandled, got %v", unhandled)
	}
	if got, _ := exportNamesIn("pub use path::name;"); len(got) != 1 || got[0] != "name" {
		t.Fatalf("single export yielded %v, want [name]", got)
	}
	// sol round-9 P2: a trailing line comment must not glue the export
	// to the declaration after it, and two declarations sharing one
	// physical line must each be examined.
	commented, unhandled := exportNamesIn(strings.Join([]string{
		"pub use alpha::observer; // observer",
		"pub use error::{Error, ErrorCode, Result}; // authority",
	}, "\n"))
	if len(unhandled) != 0 {
		t.Fatalf("commented exports must be handled, got unhandled %v", unhandled)
	}
	wantCommented := []string{"observer", "Error", "ErrorCode", "Result"}
	if len(commented) != len(wantCommented) {
		t.Fatalf("commented exports yielded %v, want %v", commented, wantCommented)
	}
	for i := range wantCommented {
		if commented[i] != wantCommented[i] {
			t.Fatalf("commented exports yielded %v, want %v", commented, wantCommented)
		}
	}
	shared, unhandled := exportNamesIn("pub use beta::one; pub use gamma::two;")
	if len(unhandled) != 0 || len(shared) != 2 || shared[0] != "one" || shared[1] != "two" {
		t.Fatalf("two declarations on one line yielded %v (unhandled %v)", shared, unhandled)
	}
	// Attributed declarations (the walker found two in the real source
	// on its first fail-closed run): the attribute belongs to the
	// declaration it precedes.
	attributed, unhandled := exportNamesIn(strings.Join([]string{
		"#[doc(hidden)]",
		"pub mod c_abi_support;",
		"#[cfg(all(unix, feature = \"x\"))]",
		"pub use delta::three;",
	}, "\n"))
	if len(unhandled) != 0 || len(attributed) != 2 || attributed[0] != "c_abi_support" || attributed[1] != "three" {
		t.Fatalf("attributed exports yielded %v (unhandled %v)", attributed, unhandled)
	}
	// A tab between the keywords is valid Rust spelling (sol round-10
	// P2): the normalized chunk must recognize it.
	tabs, unhandled := exportNamesIn("pub\tuse epsilon::{four, five};\npub\tmod\ttabbed;")
	if len(unhandled) != 0 || len(tabs) != 3 || tabs[0] != "four" || tabs[1] != "five" || tabs[2] != "tabbed" {
		t.Fatalf("tab-spelled exports yielded %v (unhandled %v)", tabs, unhandled)
	}
	// A block comment is lexical whitespace (sol round-11 P2), nested
	// per the Rust Reference, and may span lines.
	// A block comment is lexical whitespace (sol round-11 P2), nested
	// per the Rust Reference, and may span lines — but a "/*" inside a
	// LINE COMMENT or a STRING must not open one (sol round-12 P2):
	// the lexer honors context in one scan.
	contexted, unhandled := exportNamesIn(strings.Join([]string{
		"// /*",
		"pub use theta::{nine, ten};",
		"// */",
		"#[doc = \"/*\"]",
		"pub use iota::eleven;",
		"#[doc = \"*/\"]",
		"pub mod fault;",
	}, "\n"))
	wantContexted := []string{"nine", "ten", "eleven", "fault"}
	if len(unhandled) != 0 || len(contexted) != len(wantContexted) {
		t.Fatalf("context-lexed exports yielded %v (unhandled %v), want %v", contexted, unhandled, wantContexted)
	}
	for i := range wantContexted {
		if contexted[i] != wantContexted[i] {
			t.Fatalf("context-lexed exports yielded %v, want %v", contexted, wantContexted)
		}
	}
	blocked, unhandled := exportNamesIn(strings.Join([]string{
		"pub /* audit */ use zeta::{six, seven};",
		"pub /* multi",
		"line, nested /* inner */ still */ use eta::eight;",
	}, "\n"))
	if len(unhandled) != 0 || len(blocked) != 3 || blocked[0] != "six" || blocked[1] != "seven" || blocked[2] != "eight" {
		t.Fatalf("block-comment exports yielded %v (unhandled %v)", blocked, unhandled)
	}
	// sol round-13 P2 (literals): a character literal's quote must not
	// open a string, and raw strings do not interpret escapes —
	// otherwise balanced delimiters erase the exports between them.
	literals, unhandled := exportNamesIn(strings.Join([]string{
		"const _: char = '\"';",
		"pub use kappa::{twelve, thirteen};",
		"const _: char = '\"';",
		`#[doc = r"C:\\"]`,
		"pub use lambda::fourteen;",
		`#[doc = "\""]`,
		"pub mod fault;",
	}, "\n"))
	wantLiterals := []string{"twelve", "thirteen", "fourteen", "fault"}
	if len(unhandled) != 0 || len(literals) != len(wantLiterals) {
		t.Fatalf("literal-boundary exports yielded %v (unhandled %v), want %v", literals, unhandled, wantLiterals)
	}
	for i := range wantLiterals {
		if literals[i] != wantLiterals[i] {
			t.Fatalf("literal-boundary exports yielded %v, want %v", literals, wantLiterals)
		}
	}
	// sol round-13 P2 (public items): a pub item's declared name joins
	// the inventory check when the chunk is complete (semicolon- or
	// brace-free name position); a pub fn whose body has no semicolon
	// extends the chunk into following items, and that glued shape is
	// unhandled BY DESIGN — the gate fails closed until the walker is
	// extended, never silently accepts.
	items, unhandled := exportNamesIn(strings.Join([]string{
		"#[derive(Debug)]",
		"pub struct UnrecordedGateExport;",
		"pub const ANSWER: u8 = 3;",
	}, "\n"))
	if len(unhandled) != 0 || len(items) != 2 ||
		items[0] != "UnrecordedGateExport" || items[1] != "ANSWER" {
		t.Fatalf("public items yielded %v (unhandled %v)", items, unhandled)
	}
	if _, unhandled := exportNamesIn("pub opaque Widget;"); len(unhandled) != 1 {
		t.Fatalf("an unrecognized pub item must be unhandled, got %v", unhandled)
	}
	glued, unhandled := exportNamesIn(strings.Join([]string{
		// sol round-14 P2: a forwarding function's brace body chunks
		// together with the declarations that follow it (terminating
		// semicolons present, whitespace before the parens) — the
		// combined chunk must be refused whole, never partially
		// accepted for its first public name.
		"pub fn creator_only_requested () -> bool { publication::security::creator_only_requested() } pub use epsilon::{four, five};",
	}, "\n"))
	if len(glued) != 0 || len(unhandled) != 1 {
		t.Fatalf("a combined fn-body+export chunk must be refused, got names %v unhandled %v", glued, unhandled)
	}
	afterFn, unhandled := exportNamesIn("pub fn one() -> bool { true } pub struct After;")
	if len(afterFn) != 0 || len(unhandled) != 1 {
		t.Fatalf("a fn followed by a struct must be refused, got %v %v", afterFn, unhandled)
	}
	groupPlus, unhandled := exportNamesIn("pub use path::{x} pub mod more;")
	if len(groupPlus) != 0 || len(unhandled) != 1 {
		t.Fatalf("an export group followed by a module must be refused, got %v %v", groupPlus, unhandled)
	}
	if only, unhandled := exportNamesIn("pub(crate) mod internal;\n"); len(unhandled) != 0 || len(only) != 0 {
		t.Fatalf("crate-local visibility must pass as ordinary code, got %v %v", only, unhandled)
	}
}

// TestParityRustSourceExportsAreInventoried fails when lib.rs publishes a
// name the frozen inventory does not record. The inventory is not regenerated
// by the test; a missing row is the signal to regenerate it and record the
// Go side in the ledger.
func TestParityRustSourceExportsAreInventoried(t *testing.T) {
	source, err := os.ReadFile("../rust/iprange-livedb/src/lib.rs")
	if err != nil {
		t.Fatal(err)
	}
	inventory := loadRustInventory(t)
	recorded := map[string]bool{}
	for _, row := range inventory {
		recorded[row.ref] = true
		if slash := strings.LastIndex(row.ref, "::"); slash >= 0 {
			recorded[row.ref[slash+2:]] = true
		}
	}
	names, unhandled := exportNamesIn(string(source))
	for _, declaration := range unhandled {
		t.Errorf("unhandled export syntax (fail closed): %s", declaration)
	}
	var missing []string
	for _, name := range names {
		if recorded[name] || rustSourceExportsRecorded[name] {
			continue
		}
		missing = append(missing, name)
	}
	if len(missing) > 0 {
		t.Errorf("Rust public exports missing from parity_rust_public.tsv: %s", strings.Join(missing, ", "))
	}
}
