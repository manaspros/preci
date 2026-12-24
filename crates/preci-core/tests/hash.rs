use indexmap::IndexMap;
use preci_core::hash::canonical_hash;

#[test]
fn key_order_irrelevant() {
    let mut a = IndexMap::new();
    a.insert("alpha", 1);
    a.insert("beta", 2);
    a.insert("gamma", 3);
    let mut b = IndexMap::new();
    b.insert("gamma", 3);
    b.insert("alpha", 1);
    b.insert("beta", 2);
    assert_eq!(canonical_hash(&a), canonical_hash(&b));
    b.insert("beta", 9);
    assert_ne!(canonical_hash(&a), canonical_hash(&b));
    assert_eq!(canonical_hash(&a).len(), 64);
}
