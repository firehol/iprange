package format

import "sort"

const ownerStart = 304
const ownerCapacity = 128

// OwnerCounts holds absolute counts for existing positive dictionary entries.
type OwnerCounts struct {
	ids    [ownerCapacity]uint32
	values [ownerCapacity]uint64
	n      int
}

func ownerEnd(p []byte) int {
	n := U32(p[ownerStart:])
	if n > ownerCapacity {
		return -1
	}
	if n == 0 {
		return ownerStart
	}
	return ownerStart + 4 + int(n)*12
}

func validCounts(p []byte) bool {
	end := ownerEnd(p)
	if end < 0 {
		return false
	}
	for _, v := range p[end:] {
		if v != 0 {
			return false
		}
	}
	if end == ownerStart {
		return true
	}
	max := U64(p[80:])
	switch p[12] {
	case ValueKindStructured:
		max = U64(p[200:])
	case ValueKindMembership:
	default:
		return false
	}
	if uint64(U32(p[ownerStart:])) > U64(p[104:]) {
		return false
	}
	var prev uint32
	for at := ownerStart + 4; at < end; at += 12 {
		id, count := U32(p[at:]), U64(p[at+4:])
		if id <= prev || uint64(id) >= U64(p[112:]) || count == 0 || count > max {
			return false
		}
		prev = id
	}
	return true
}

func (c *OwnerCounts) Read(p []byte) error {
	c.n = 0
	if len(p) != PageSize {
		return badProof()
	}
	if !HasProof(p) {
		return nil
	}
	if !validCounts(p) {
		return badProof()
	}
	c.n = int(U32(p[ownerStart:]))
	for i := range c.n {
		at := ownerStart + 4 + i*12
		c.ids[i] = U32(p[at:])
		c.values[i] = U64(p[at+4:])
	}
	return nil
}

func (c *OwnerCounts) write(p []byte) error {
	if c.n == 0 {
		return nil
	}
	PutU32(p[ownerStart:], uint32(c.n))
	for i := range c.n {
		at := ownerStart + 4 + i*12
		PutU32(p[at:], c.ids[i])
		PutU64(p[at+4:], c.values[i])
	}
	if !validCounts(p) {
		return badProof()
	}
	return nil
}

func (c *OwnerCounts) Len() int { return c.n }
func (c *OwnerCounts) index(id uint32) int {
	return sort.Search(c.n, func(i int) bool { return c.ids[i] >= id })
}
func (c *OwnerCounts) Get(id uint32) uint64 {
	i := c.index(id)
	if i < c.n && c.ids[i] == id {
		return c.values[i]
	}
	return 0
}

func (c *OwnerCounts) Set(id uint32, count uint64) bool {
	i := c.index(id)
	if i < c.n && c.ids[i] == id {
		if count == 0 {
			copy(c.ids[i:], c.ids[i+1:c.n])
			copy(c.values[i:], c.values[i+1:c.n])
			c.n--
		} else {
			c.values[i] = count
		}
		return true
	}
	if count == 0 {
		return true
	}
	if c.n == ownerCapacity {
		return false
	}
	copy(c.ids[i+1:], c.ids[i:c.n])
	copy(c.values[i+1:], c.values[i:c.n])
	c.n++
	c.ids[i], c.values[i] = id, count
	return true
}
