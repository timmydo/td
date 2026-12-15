//! Unix names and the root path around the portable usage tree.
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use td_dua_model::tree::{self, Arena};
pub use tree::{Error, Identity, Kind, Measure, NodeId, Size, MAX_NODES, ROOT};
pub type Node = tree::Node<OsString>;

#[derive(Debug)]
pub struct Tree {
    root: PathBuf,
    arena: Arena<OsString>,
}

impl std::ops::Deref for Tree {
    type Target = Arena<OsString>;
    fn deref(&self) -> &Self::Target {
        &self.arena
    }
}

impl std::ops::DerefMut for Tree {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.arena
    }
}

impl Tree {
    pub fn new(root: PathBuf, mut node: Node) -> Self {
        node.name = root.as_os_str().to_owned();
        Self {
            root,
            arena: Arena::new(node),
        }
    }

    pub fn root_path(&self) -> &Path {
        &self.root
    }

    /// The node's path: the root's, then each name down to it.
    pub fn path(&self, id: NodeId) -> Option<PathBuf> {
        let mut names: Vec<&OsStr> = Vec::new();
        let mut at = self.get(id)?;
        while let Some(parent) = at.parent {
            names.push(&at.name);
            at = self.get(parent)?;
        }
        let mut path = self.root.clone();
        for name in names.iter().rev() {
            path.push(name);
        }
        Some(path)
    }

    pub fn graft(&mut self, at: NodeId, sub: Tree) -> Result<(), Error> {
        self.arena.graft(at, sub.arena)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, bytes: u64) -> Node {
        Node::new(
            name.into(),
            Kind::File,
            Size {
                allocated: bytes,
                apparent: bytes,
            },
            bytes as i64,
            Identity::default(),
        )
    }

    fn dir(name: &str) -> Node {
        Node::new(
            name.into(),
            Kind::Dir,
            Size::default(),
            0,
            Identity::default(),
        )
    }

    fn sample() -> (Tree, NodeId, NodeId, NodeId) {
        let mut tree = Tree::new("/r".into(), dir("r"));
        let a = tree.push(ROOT, dir("a")).unwrap();
        let x = tree.push(a, file("x", 10)).unwrap();
        let y = tree.push(ROOT, file("y", 5)).unwrap();
        tree.sum();
        (tree, a, x, y)
    }

    #[test]
    fn sums_and_paths() {
        let (tree, a, x, y) = sample();
        let root = tree.root().unwrap();
        assert_eq!(root.total.allocated, 15);
        assert_eq!(root.files, 2);
        assert_eq!(root.modified, 10);
        assert_eq!(tree.get(a).unwrap().total.apparent, 10);
        assert_eq!(tree.path(x).unwrap(), PathBuf::from("/r/a/x"));
        assert_eq!(tree.path(ROOT).unwrap(), PathBuf::from("/r"));
        assert!(tree.within(x, a) && tree.within(x, ROOT) && !tree.within(y, a));
        assert_eq!(tree.ancestors(x), vec![a, ROOT]);
    }

    #[test]
    fn remove_carries_totals_and_retires_ids() {
        let (mut tree, a, x, _) = sample();
        tree.remove(a).unwrap();
        assert!(tree.get(a).is_none() && tree.get(x).is_none());
        let root = tree.root().unwrap();
        assert_eq!((root.total.allocated, root.files, root.modified), (5, 1, 5));
        assert_eq!(tree.remove(a), Err(Error::Gone));
        assert_eq!(tree.remove(ROOT), Err(Error::Gone));
    }

    #[test]
    fn graft_at_the_root_and_paths_back() {
        let (mut tree, a, x, _) = sample();
        assert_eq!(tree.relative(x, ROOT), Some(vec!["a".into(), "x".into()]));
        assert_eq!(tree.relative(x, a), Some(vec!["x".into()]));
        assert_eq!(tree.relative(a, x), None);
        let mut sub = Tree::new("/r".into(), dir("r"));
        sub.push(ROOT, file("only", 7)).unwrap();
        sub.sum();
        tree.graft(ROOT, sub).unwrap();
        let root = tree.root().unwrap();
        assert_eq!((root.total.allocated, root.files, root.modified), (7, 1, 7));
        assert_eq!(tree.path(ROOT).unwrap(), PathBuf::from("/r"));
        let only = tree.resolve(ROOT, &["only".into()]).unwrap();
        assert_eq!(tree.path(only).unwrap(), PathBuf::from("/r/only"));
        assert_eq!(tree.resolve(ROOT, &["a".into()]), None);
        tree.set_own(
            only,
            Size {
                allocated: 9,
                apparent: 9,
            },
        )
        .unwrap();
        assert_eq!(tree.root().unwrap().total.apparent, 9);
    }

    #[test]
    fn graft_replaces_a_subtree_under_its_old_id() {
        let (mut tree, a, x, _) = sample();
        let mut sub = Tree::new("/r/a".into(), dir("a"));
        let z = sub.push(ROOT, file("z", 100)).unwrap();
        sub.push(ROOT, file("w", 1)).unwrap();
        sub.sum();
        let before = tree.len();
        tree.graft(a, sub).unwrap();
        assert!(tree.get(x).is_none());
        let node = tree.get(a).unwrap();
        assert_eq!(node.name, "a");
        assert_eq!(node.total.allocated, 101);
        assert_eq!(node.children.len(), 2);
        let new_z = before as NodeId + z - 1;
        assert_eq!(tree.path(new_z).unwrap(), PathBuf::from("/r/a/z"));
        assert_eq!(tree.root().unwrap().total.allocated, 106);
        assert_eq!(tree.root().unwrap().files, 3);
    }
}
