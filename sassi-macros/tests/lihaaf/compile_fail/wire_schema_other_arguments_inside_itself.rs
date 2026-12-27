// `Tree<u8>` inside `Tree<A>` is another type, and its schema would need itself.
use sassi::Cacheable;
use sassi::__private::serde::{Deserialize, Serialize};
use sassi::wire::WireSchema;

#[derive(Serialize, Deserialize, WireSchema)]
#[serde(crate = "sassi::__private::serde")]
enum Tree<A> {
    Leaf(A),
    Node(Box<Tree<u8>>),
}

#[derive(Serialize, Deserialize, Cacheable)]
#[serde(crate = "sassi::__private::serde")]
struct Row {
    id: i64,
    tree: Tree<i32>,
}

fn main() {
    let row = Row {
        id: 1,
        tree: Tree::Leaf(1),
    };
    let _ = sassi::wire::to_vec(&row);
}
