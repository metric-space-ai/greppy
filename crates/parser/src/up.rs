//! The node around a node. `Node::parent` of tree-sitter searches it from the
//! root on every call, which took a third of the time to read a project; the
//! passes over a file ask for it many times per name. Here the tree of that
//! file is walked once and every later answer is looked up.

use std::cell::RefCell;
use std::collections::HashMap;

use tree_sitter::ffi::TSNode;
use tree_sitter::{Node, Tree};

struct Parents {
    /// Keeps the nodes in memory, so that no other node can have their ids.
    tree: Tree,
    /// Node id → where its parent is in `around`. Without punctuation and
    /// keywords, which are half of all nodes and hardly ever asked for.
    of: HashMap<usize, u32, foldhash::fast::RandomState>,
    around: Vec<TSNode>,
    walked: bool,
}

thread_local! {
    static PARENTS: RefCell<Option<Parents>> = const { RefCell::new(None) };
}

/// Answer [`Up::up`] for the nodes of this tree from now on.
pub(crate) fn remember(tree: &Tree) {
    PARENTS.with(|parents| {
        *parents.borrow_mut() = Some(Parents {
            tree: tree.clone(),
            of: HashMap::default(),
            around: Vec::new(),
            walked: false,
        });
    });
}

pub(crate) fn forget() {
    PARENTS.with(|parents| parents.borrow_mut().take());
}

impl Parents {
    fn walk(&mut self) {
        let mut cursor = self.tree.walk();
        let mut path: Vec<u32> = Vec::new();
        loop {
            let node = cursor.node();
            if let Some(parent) = path.last().filter(|_| node.is_named()) {
                self.of.insert(node.id(), *parent);
            }
            if cursor.goto_first_child() {
                path.push(self.around.len() as u32);
                self.around.push(node.into_raw());
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    self.walked = true;
                    return;
                }
                path.pop();
            }
        }
    }

    fn of(&mut self, node: TSNode) -> Option<TSNode> {
        if !self.walked {
            self.walk();
        }
        let at = *self.of.get(&(node.id as usize))?;
        if at == 0 {
            // Copies of a tree share all nodes except the root.
            // SAFETY: `node` belongs to that tree.
            return Some(unsafe { tree_sitter::ffi::ts_tree_root_node(node.tree) });
        }
        let mut parent = *self.around.get(at as usize)?;
        parent.tree = node.tree;
        Some(parent)
    }
}

pub(crate) trait Up: Sized {
    /// As `Node::parent`.
    fn up(&self) -> Option<Self>;
}

impl Up for Node<'_> {
    fn up(&self) -> Option<Self> {
        let known = PARENTS.with(|parents| parents.borrow_mut().as_mut()?.of(self.into_raw()));
        match known {
            // SAFETY: The node was made by a cursor on a tree with the same
            // nodes: `remember` keeps them alive, so a node with this id is
            // one of them. It is given the tree of `self`, which lives as long
            // as the lifetime that both share.
            Some(parent) => Some(unsafe { Self::from_raw(parent) }),
            None => self.parent(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn up_is_the_parent_in_every_tree() {
        let sources = [
            (
                crate::Language::Python,
                "class A:\n    def f(self, x):\n        return [g(x) for x in x if x]\n",
            ),
            (
                crate::Language::JavaScript,
                "const a = { b: () => c(d), ...e };\nclass F { g() { return `h${i}`; } }\n",
            ),
            (
                crate::Language::Rust,
                "impl<T> A<T> { fn f(&self) -> Option<T> { g!(self.x); None } }\n",
            ),
        ];
        for (language, source) in sources {
            let tree = crate::parse(language, source.as_bytes()).unwrap();
            let other = crate::parse(language, source.as_bytes()).unwrap();
            remember(&tree);
            for tree in [&tree, &other] {
                let mut stack = vec![tree.root_node()];
                while let Some(node) = stack.pop() {
                    assert_eq!(node.up(), node.parent(), "{node:?}");
                    let (up, parent) = (node.up(), node.parent());
                    let place = |node: Node<'_>| (node.kind(), node.range(), node.child_count());
                    assert_eq!(up.map(place), parent.map(place));
                    stack.extend(node.children(&mut node.walk()));
                }
            }
            forget();
        }
    }
}
