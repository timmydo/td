//! Many small histories made by a fixed rule, each sent to a client from
//! every commit that it may hold.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone)]
enum Node {
    File(Vec<u8>),
    Folder(BTreeMap<String, Node>),
}

type Path = Vec<String>;

impl Node {
    fn at(&self, path: &[String]) -> Option<&Node> {
        path.iter().try_fold(self, |node, name| match node {
            Node::Folder(entries) => entries.get(name),
            Node::File(_) => None,
        })
    }

    /// Put `node` at a path whose folder exists, or take away what is there
    /// unless it is the last in its folder.
    fn put(&mut self, path: &[String], node: Option<Node>) {
        let Some((name, folder)) = path.split_last() else {
            if let Some(node @ Node::Folder(_)) = node {
                *self = node;
            }
            return;
        };
        let mut at = self;
        for name in folder {
            let Node::Folder(entries) = at else { return };
            let Some(next) = entries.get_mut(name) else {
                return;
            };
            at = next;
        }
        let Node::Folder(entries) = at else { return };
        match node {
            Some(node) => {
                entries.insert(name.clone(), node);
            }
            None if entries.len() > 1 => {
                entries.remove(name);
            }
            None => {}
        }
    }

    /// Every path below this node, and its own, by whether it is a folder.
    fn paths(&self, prefix: &Path, files: &mut Vec<Path>, folders: &mut Vec<Path>) {
        let Node::Folder(entries) = self else {
            files.push(prefix.clone());
            return;
        };
        folders.push(prefix.clone());
        for (name, node) in entries {
            let mut path = prefix.clone();
            path.push(name.clone());
            node.paths(&path, files, folders);
        }
    }

    fn height(&self) -> usize {
        match self {
            Node::File(_) => 0,
            Node::Folder(entries) => {
                1 + entries.values().map(Node::height).max().unwrap_or_default()
            }
        }
    }
}

struct Rule(u64);

impl Rule {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % n
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }

    // Lines that do not compress, so that a delta is the shorter form.
    fn text(&mut self) -> Vec<u8> {
        let line = |_| format!("{:016x}\n", self.below(usize::MAX));
        (0..6).map(line).collect::<String>().into_bytes()
    }

    // Folders within each other that hold the same files, so that a delta
    // pays between any two of them.
    fn start(&mut self, levels: usize) -> Node {
        let files: Vec<_> = (0..7).map(|n| (format!("f{n}"), self.text())).collect();
        let mut node: Option<Node> = None;
        for level in 0..levels {
            let mut entries: BTreeMap<_, _> = files
                .iter()
                .map(|(name, text)| (name.clone(), Node::File(text.clone())))
                .collect();
            entries.insert("own".into(), Node::File(vec![b'0' + level as u8]));
            entries.extend(node.map(|n| ("sub".to_owned(), n)));
            node = Some(Node::Folder(entries));
        }
        node.unwrap()
    }

    /// The next version of `now`, which came after `past`.
    fn change(&mut self, now: &Node, past: &[Node]) -> Node {
        let mut next = now.clone();
        let (mut files, mut folders) = (Vec::new(), Vec::new());
        now.paths(&Vec::new(), &mut files, &mut folders);
        let old = self.pick(past);
        match self.below(8) {
            // Restore a file or a folder, or bring it back.
            0 | 1 => {
                let (mut files, mut folders) = (Vec::new(), Vec::new());
                old.paths(&Vec::new(), &mut files, &mut folders);
                let from = if self.below(2) == 0 { files } else { folders };
                let path = self.pick(&from);
                next.put(path, old.at(path).cloned());
            }
            // Move a folder up a level, over the one it is in.
            2 | 3 => {
                let path = self.pick(&folders);
                if let Some((_, above)) = path.split_last() {
                    next.put(above, now.at(path).cloned());
                }
            }
            // Move a folder down a level, into a copy of itself.
            4 => {
                let path = self.pick(&folders);
                let mut folder = now.at(path).cloned().unwrap();
                if now.height() < 5 {
                    folder.put(&["sub".to_owned()], now.at(path).cloned());
                    next.put(path, Some(folder));
                }
            }
            // Copy a file or a folder to another folder.
            5 => {
                let from = if self.below(2) == 0 { &files } else { &folders };
                let node = now.at(self.pick(from)).cloned().unwrap();
                let mut path = self.pick(&folders).clone();
                path.push((*self.pick(&["sub", "f3", "copy"])).to_owned());
                if path.len() + node.height() < 6 {
                    next.put(&path, Some(node));
                }
            }
            6 => {
                let from = if self.below(2) == 0 { &files } else { &folders };
                next.put(self.pick(from), None);
            }
            _ => {}
        }
        // Most commits change a file besides, so that not all of a folder
        // is an old one.
        if self.below(4) != 0 {
            let (mut files, mut folders) = (Vec::new(), Vec::new());
            next.paths(&Vec::new(), &mut files, &mut folders);
            let path = self.pick(&files);
            if let Some(Node::File(text)) = next.at(path) {
                let mut text = text.clone();
                text.extend(format!("{:04x}\n", self.below(1 << 16)).bytes());
                next.put(path, Some(Node::File(text)));
            }
        }
        next
    }
}

#[derive(Default)]
struct World {
    objects: BTreeMap<Id, (Kind, Vec<u8>)>,
    commits: Vec<Id>,
    /// What each commit reaches.
    closures: Vec<BTreeSet<Id>>,
}

impl World {
    fn add(&mut self, kind: Kind, body: Vec<u8>, reached: &mut BTreeSet<Id>) -> Id {
        let id = id(kind.name(), &body);
        reached.insert(id);
        if let Some(there) = self.objects.get(&id) {
            assert!(there.0 == kind && there.1 == body);
            return id;
        }
        self.objects.insert(id, (kind, body));
        id
    }

    fn node(&mut self, node: &Node, reached: &mut BTreeSet<Id>) -> Id {
        let entries = match node {
            Node::File(text) => return self.add(Kind::Blob, text.clone(), reached),
            Node::Folder(entries) => entries,
        };
        let mut body = Vec::new();
        for (name, node) in entries {
            let mode = match node {
                Node::File(_) => "100644",
                Node::Folder(_) => "40000",
            };
            let id = self.node(node, reached);
            body.extend(format!("{mode} {name}\0").bytes());
            body.extend_from_slice(id.as_bytes());
        }
        self.add(Kind::Tree, body, reached)
    }

    fn commit(&mut self, root: &Node, parents: &[usize], date: u64) {
        let mut reached = BTreeSet::new();
        let tree = self.node(root, &mut reached);
        let mut body = format!("tree {tree}\n");
        for &p in parents {
            body.push_str(&format!("parent {}\n", self.commits[p]));
            reached.extend(&self.closures[p]);
        }
        let n = self.commits.len();
        body.push_str(&format!(
            "author T <a> {date} +0000\ncommitter T <a> {date} +0000\n\n{n}\n"
        ));
        let commit = self.add(Kind::Commit, body.into_bytes(), &mut reached);
        self.commits.push(commit);
        self.closures.push(reached);
    }

    /// Resolve what a client that reaches `held` was sent, in the order of
    /// the pack, and hold it to what the export promises.
    fn receive(&self, out: &[u8], held: &BTreeSet<Id>, thin: bool) -> Result<Tally, String> {
        let a = Alloc::UNLIMITED;
        let mut sent: BTreeMap<Id, (Kind, Vec<u8>, usize, usize)> = BTreeMap::new();
        let mut outside = BTreeSet::new();
        let mut tally = Tally::default();
        let mut input = &out[12..out.len() - 20];
        while !input.is_empty() {
            let budget = &mut Budget::bounded().inflation;
            let (base, data) = entry(&a, Format::Sha1, &mut input, 12, budget).unwrap();
            let (kind, body, depth, chain) = match base {
                Base::Whole(kind) => (kind, data, 0, 0),
                Base::Offset(_) => return Err("a delta by offset".into()),
                Base::Reference(name) => {
                    let (kind, base, depth, chain) = match sent.get(&name) {
                        Some((kind, body, depth, chain)) => (*kind, body, *depth, *chain),
                        None if thin && held.contains(&name) => {
                            outside.insert(name);
                            let (kind, body) = &self.objects[&name];
                            (*kind, body, 0, 0)
                        }
                        None => return Err(format!("{name} is no base yet")),
                    };
                    let mut object = Vec::new();
                    let start = reconstruct(
                        &a,
                        &data,
                        base,
                        MAX_OBJECT,
                        Bound::Object,
                        kind,
                        &mut object,
                    )
                    .unwrap();
                    object.drain(..start);
                    tally.deltas += 1;
                    let chain = chain + object.len();
                    (kind, object, depth + 1, chain)
                }
            };
            if depth > usize::from(DEPTH) || chain > MAX_CHAIN_BYTES {
                return Err(format!("a chain of {depth}, {chain} bytes"));
            }
            tally.deepest = tally.deepest.max(depth);
            let id = id(kind.name(), &body);
            if sent.insert(id, (kind, body, depth, chain)).is_some() {
                return Err(format!("{id} twice"));
            }
        }
        if let Some(id) = outside.iter().find(|id| sent.contains_key(id)) {
            return Err(format!("{id} came after its delta"));
        }
        // With what the client held, the tip's closure and nothing else.
        let all = self.closures.last().unwrap();
        for id in all {
            match sent.get(id) {
                Some((kind, body, ..)) => {
                    let (was, bytes) = &self.objects[id];
                    if kind != was || body != bytes {
                        return Err(format!("{id} is another object"));
                    }
                }
                None if held.contains(id) => {}
                None => return Err(format!("{id} is missing")),
            }
        }
        if let Some(id) = sent.keys().find(|id| !all.contains(id)) {
            return Err(format!("{id} is not the tip's"));
        }
        tally.outside = outside.len();
        Ok(tally)
    }

    /// Send the last commit's closure to a client at each commit in turn.
    fn send(&self, name: &str) -> Tally {
        let a = Alloc::UNLIMITED;
        // A line that nothing merged is not of this snapshot.
        let all = self.closures.last().unwrap();
        let mut data = Vec::new();
        for (kind, body) in all.iter().map(|id| &self.objects[id]) {
            let tag = match kind {
                Kind::Commit => 1,
                Kind::Tree => 2,
                _ => 3,
            };
            whole(&mut data, tag, body);
        }
        let bytes = pack(all.len() as u32, &data);
        let top = self.commits.last().unwrap().to_string();
        let mut reader = tip(&top).reader(&a, &bytes, None, digest).unwrap();
        let mut sum = Tally::default();
        for (n, &held) in self.commits.iter().enumerate() {
            if !all.contains(&held) {
                continue;
            }
            for thin in [true, false] {
                let mut out = Vec::new();
                reader
                    .export_missing(&[held], thin, &mut out)
                    .unwrap()
                    .unwrap();
                let got = self
                    .receive(&out, &self.closures[n], thin)
                    .map_err(|e| format!("{name}, held {n}, thin {thin}: {e}"))
                    .unwrap();
                sum.deltas += got.deltas;
                sum.outside += got.outside;
                sum.deepest = sum.deepest.max(got.deepest);
            }
        }
        sum
    }
}

#[derive(Default)]
struct Tally {
    deltas: usize,
    outside: usize,
    deepest: usize,
}

#[test]
fn every_history_gives_a_pack_whose_bases_come_first_or_stay_out() {
    let mut sum = Tally::default();
    for seed in 1..=12u64 {
        let mut rule = Rule(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let levels = 2 + rule.below(3);
        let mut world = World::default();
        let mut trees = vec![rule.start(levels)];
        world.commit(&trees[0], &[], 1000);
        for n in 1..9usize {
            // Now and then a commit goes on from an older one, merges one,
            // or claims to be older than its parent.
            let on = if rule.below(6) == 0 {
                rule.below(n)
            } else {
                n - 1
            };
            let next = rule.change(&trees[on], &trees);
            let other = rule.below(n);
            let parents = [on, other];
            let merge = usize::from(other != on && rule.below(5) == 0);
            let skew = if rule.below(6) == 0 { 500 } else { 0 };
            world.commit(&next, &parents[..1 + merge], 1000 + 10 * n as u64 - skew);
            trees.push(next);
        }
        let got = world.send(&format!("history {seed}"));
        sum.deltas += got.deltas;
        sum.outside += got.outside;
    }
    // The rule does make what this is about.
    assert!(sum.deltas > 1000 && sum.outside > 100);
}

#[test]
fn a_folder_that_moves_up_is_not_written_after_its_delta() {
    let mut rule = Rule(7);
    let root = rule.start(4);
    let sub = ["sub".to_owned()];
    let mut world = World::default();
    world.commit(&root, &[], 1000);
    world.commit(root.at(&sub).unwrap(), &[0], 1010);
    assert!(world.send("up").outside > 0);
}

#[test]
fn a_long_chain_stays_within_its_depth() {
    let mut rule = Rule(3);
    let mut tree = rule.start(1);
    let file = ["f1".to_owned()];
    let mut world = World::default();
    world.commit(&tree, &[], 1000);
    for n in 1..=usize::from(DEPTH) + 8 {
        let mut text = match tree.at(&file) {
            Some(Node::File(text)) => text.clone(),
            _ => Vec::new(),
        };
        text.extend(format!("{n}\n").bytes());
        tree.put(&file, Some(Node::File(text)));
        world.commit(&tree, &[n - 1], 1000 + n as u64);
    }
    assert_eq!(world.send("long").deepest, usize::from(DEPTH));
}
