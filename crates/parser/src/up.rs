//! The node around a node. `Node::parent` of tree-sitter searches it from the
//! root on every call, which took a third of the time to read a project; the
//! passes over a file ask for it many times per name. Here the tree of that
//! file is walked once and every later answer is looked up.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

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
    /// See [`each`]. Empty if there are more than `MANY`.
    named: Rc<Vec<TSNode>>,
    /// See [`by_name`].
    names: Option<HashMap<String, Vec<TSNode>>>,
}

/// So many nodes need 32 MB. A larger file is walked anew each time.
const MANY: usize = 1_000_000;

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
            named: Rc::default(),
            names: None,
        });
    });
}

pub(crate) fn forget() {
    PARENTS.with(|parents| parents.borrow_mut().take());
}

/// The nodes that `list` has under `name` for the root of the tree of `node`.
/// It is asked once per file.
pub(crate) fn by_name<'t>(
    node: Node<'t>,
    name: &str,
    list: impl FnOnce(Node<'t>) -> HashMap<String, Vec<Node<'t>>>,
) -> Vec<Node<'t>> {
    // SAFETY: The tree of `node` lives as long as `node`.
    let root: Node<'t> =
        unsafe { Node::from_raw(tree_sitter::ffi::ts_tree_root_node(node.into_raw().tree)) };
    let is_known = PARENTS.with(|parents| {
        let mut parents = parents.borrow_mut();
        let known = parents.as_mut()?;
        // Only the root of a tree with the same nodes has the same children.
        let first = |root: Node<'_>| root.child(0).map(|child| child.id());
        (first(known.tree.root_node()) == first(root)).then_some(known.names.is_some())
    });
    let Some(is_known) = is_known else {
        return list(root).remove(name).unwrap_or_default();
    };
    if !is_known {
        let raw = |nodes: Vec<Node<'_>>| nodes.into_iter().map(|node| node.into_raw()).collect();
        let all = list(root)
            .into_iter()
            .map(|(name, nodes)| (name, raw(nodes)));
        let all = all.collect();
        PARENTS.with(|parents| {
            if let Some(known) = parents.borrow_mut().as_mut() {
                known.names = Some(all);
            }
        });
    }
    PARENTS.with(|parents| {
        let parents = parents.borrow();
        let names = parents.as_ref().and_then(|known| known.names.as_ref());
        let found = names.and_then(|names| names.get(name));
        let found = found.into_iter().flatten().copied().map(|mut found| {
            found.tree = node.into_raw().tree;
            // SAFETY: As in `up`.
            unsafe { Node::from_raw(found) }
        });
        found.collect()
    })
}

/// Visits the named nodes from `root` on, each before those within it. Many
/// passes over a file do so.
pub(crate) fn each<'t>(root: Node<'t>, visit: &mut impl FnMut(Node<'t>)) {
    let known = PARENTS.with(|parents| {
        let mut parents = parents.borrow_mut();
        let known = parents.as_mut()?;
        let first = |root: Node<'_>| root.child(0).map(|child| child.id());
        // SAFETY: The tree of `root` lives as long as `root`.
        let top = unsafe { tree_sitter::ffi::ts_tree_root_node(root.into_raw().tree) };
        let is_root = top.id as usize == root.id();
        if !is_root || first(root).is_none() || first(known.tree.root_node()) != first(root) {
            return None;
        }
        if !known.walked {
            known.walk();
        }
        Some(Rc::clone(&known.named)).filter(|named| !named.is_empty())
    });
    if let Some(known) = known {
        if root.is_named() {
            visit(root);
        }
        for node in known.iter() {
            let mut node = *node;
            node.tree = root.into_raw().tree;
            // SAFETY: As in `up`.
            visit(unsafe { Node::from_raw(node) });
        }
        return;
    }
    let mut cursor = root.walk();
    loop {
        if cursor.node().is_named() {
            visit(cursor.node());
        }
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                return;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

impl Parents {
    fn walk(&mut self) {
        let mut named = Vec::new();
        let mut cursor = self.tree.walk();
        let mut path: Vec<u32> = Vec::new();
        loop {
            let node = cursor.node();
            if let Some(parent) = path.last().filter(|_| node.is_named()) {
                self.of.insert(node.id(), *parent);
                if named.len() <= MANY {
                    named.push(node.into_raw());
                }
            }
            if cursor.goto_first_child() {
                path.push(self.around.len() as u32);
                self.around.push(node.into_raw());
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    self.walked = true;
                    if named.len() <= MANY {
                        self.named = Rc::new(named);
                    }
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
                // The order is that of the text, with what is around first.
                let mut listed = Vec::new();
                each(tree.root_node(), &mut |node| listed.push(node));
                let mut stack = vec![tree.root_node()];
                let mut walked = Vec::new();
                while let Some(node) = stack.pop() {
                    walked.push(node);
                    let mut children: Vec<_> = node.named_children(&mut node.walk()).collect();
                    children.reverse();
                    stack.extend(children);
                }
                assert_eq!(listed, walked);
                let part = tree.root_node().named_child(0).unwrap();
                let mut within = Vec::new();
                each(part, &mut |node| within.push(node));
                assert_eq!(within[..], listed[1..=within.len()]);
            }
            forget();
        }
    }
}
