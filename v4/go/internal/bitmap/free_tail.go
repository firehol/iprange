package bitmap

import (
	"github.com/firehol/iprange/v4/go/internal/format"
	"github.com/firehol/iprange/v4/go/internal/tree"
)

// TakeTail only copies a bitmap path after proving its last bit is free.
func TakeTail(store BitmapStore, root *uint32, limit uint64, retired *tree.RetiredPages) (bool, error) {
	bit := uint32(limit - 1)
	if err := requireFreeBit(limit, bit); err != nil {
		return false, err
	}
	level, err := RequiredLevel(limit)
	if err != nil {
		return false, err
	}
	for number := *root; number != 0; level-- {
		page, err := store.Inspect(number)
		if err != nil {
			return false, err
		}
		header, err := checkedFreePage(store, page, number, level)
		if err != nil {
			return false, err
		}
		if level == 0 {
			word, err := LeafWord(page, LeafWordIndex(bit))
			if err != nil || word&(1<<(bit%64)) == 0 {
				return false, err
			}
			_, err = takeSelected(store, root, limit, retired, bit)
			return err == nil, err
		}
		i, err := ChildIndex(bit, level)
		if err != nil {
			return false, err
		}
		number, err = CheckedBranchChild(page, header, i, limit)
		if err != nil {
			return false, err
		}
	}
	return false, nil
}

// LowerRoot drops the now redundant branch at a bitmap height boundary.
func LowerRoot(store BitmapStore, root *uint32, limit uint64, retired *tree.RetiredPages) error {
	if *root == 0 {
		return nil
	}
	level, err := RequiredLevel(limit)
	if err != nil {
		return err
	}
	lower, err := RequiredLevel(limit - 1)
	if err != nil || level == lower {
		return err
	}
	page, err := store.Inspect(*root)
	if err != nil {
		return err
	}
	h, err := checkedFreePage(store, page, *root, level)
	if err != nil {
		return err
	}
	child, err := CheckedBranchChild(page, h, 0, limit)
	if err != nil {
		return err
	}
	if h.ItemCount != 1 || child == 0 {
		return corrupt("invalid shrinking bitmap root")
	}
	if format.U64(page[format.HeaderBorn:]) == store.TargetTxn() {
		err = store.DiscardPrivate(*root)
	} else {
		err = retired.Push(*root)
	}
	if err == nil {
		*root = child
	}
	return err
}
