//! The window's state machine: branch list -> branch review -> land log.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::cleanup;
use crate::git::{self, now_unix, Branch, DefaultRemote, Git};
use crate::land::{self, Mode, Outcome, Preview};
use crate::record;
use crate::view::{self, Document, Frame, Key, Line, Style, Ui, CYAN, GREEN, MAGENTA, RED, YELLOW};
use crate::worktrees;

mod files;

pub enum Flow {
    Continue,
    Quit,
}

enum Screen {
    List,
    Review,
    Log,
}

/// A pending yes/no decision, shown as a bar across the bottom row.
enum Prompt {
    /// Squash the reviewed branch in. The only landing that still asks: `r`
    /// runs on the keystroke, so it raises nothing.
    Squash,
    Conflict,
    Cleanup(Vec<cleanup::Candidate>),
    /// Delete a hand-picked branch (`D`), whose relation to anything landed is
    /// unknown. The targets are pinned when the prompt is raised, so confirming
    /// cannot delete more than was shown. Branches landed in this session are
    /// swept by the push that publishes them and never come through here.
    Delete {
        short: String,
        targets: Vec<land::DeleteTarget>,
    },
    /// Remove the worktrees whose branches have fully landed. Pinned when the
    /// prompt is raised, like a delete, so confirming cannot sweep more than
    /// the pane listed.
    Sweep {
        paths: Vec<String>,
    },
}

/// What a push publishes to: the remotes and their push URLs, plus whoever a
/// push-all left out. `p` names one remote, so its second half is always empty.
type Targets = (Vec<(String, String)>, Vec<(String, land::LeftOut)>);

/// Names of the remotes a push would actually reach.
fn pushable(remotes: &[(String, String)]) -> Vec<&str> {
    remotes
        .iter()
        .filter(|(_, url)| url.as_str() != git::NO_PUSH)
        .map(|(name, _)| name.as_str())
        .collect()
}

/// A branch squash-landed this session. The tip is what its remote copies are
/// checked against before a delete; the landing commit is what a push has to
/// have published before that delete may happen at all.
struct Landed {
    refname: String,
    oid: String,
    sha: String,
}

/// How many of a target's missing commits the push pane names before it says
/// how many more there are.
const SHOWN_COMMITS: usize = 10;

/// The footer's hint for the window's key list, first, so a narrow window
/// clips the others before it. A press on a footer that shows it whole
/// opens the list.
pub const KEYS_HINT: &str = "?/F1 keys";

/// Widest the branch-name column may grow, however long the longest name is.
const MAX_NAME_COL: usize = 48;

/// Usual widths of the two counted columns. Floors rather than widths: both
/// carry a branch's ahead count, which is unbounded, and a cell that overruns
/// shifts every column right of it on that row alone — a misaligned table
/// rather than a long word.
/// Six because `landed` and `!merge` are, and `--list` — which cannot measure
/// its rows without holding them all — pads to this same floor.
pub const READY_COL: usize = 6;
const COUNTS_COL: usize = 7;

struct Reviewing {
    refname: String,
    /// The tip the pane was rendered from. The landing refuses if the ref has
    /// moved since — worktrees share refs, so a concurrent fetch can move it.
    oid: String,
    /// The base tip the pane was rendered against, re-checked for the same reason.
    base_oid: String,
    /// The preview, whole, for the window's document pane.
    document: Arc<Document>,
    files: files::Files,
    empty: bool,
}

struct BranchInput {
    tip: String,
    counts: Option<(u32, u32)>,
}

pub struct CheckJob {
    revision: u64,
    base_oid: Option<String>,
    branches: Vec<BranchInput>,
}

pub struct CheckedBranches {
    revision: u64,
    readiness: Vec<record::Readiness>,
    prospects: Vec<git::Prospect>,
}

impl CheckJob {
    pub fn run(self, git: &Git, current: &AtomicU64) -> io::Result<Option<CheckedBranches>> {
        if current.load(Ordering::Relaxed) != self.revision {
            return Ok(None);
        }
        let mut readiness = td_alloc::with_capacity_in(git.admission(), self.branches.len())
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        let mut prospects = td_alloc::with_capacity_in(git.admission(), self.branches.len())
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        let base_oid = self.base_oid.as_deref();
        let base = base_oid.and_then(|oid| git.base_tree(oid).ok());
        for branch in self.branches {
            if current.load(Ordering::Relaxed) != self.revision {
                return Ok(None);
            }
            let ready = readiness_of(git, base_oid, &branch.tip, branch.counts)?;
            let prospect = git.prospect_of(
                base.as_ref(),
                &branch.tip,
                matches!(branch.counts, Some((0, _))),
            );
            td_alloc::push_in(git.admission(), &mut readiness, ready)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            td_alloc::push_in(git.admission(), &mut prospects, prospect)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
        }
        Ok(Some(CheckedBranches {
            revision: self.revision,
            readiness,
            prospects,
        }))
    }
}

pub struct App {
    git: Git,
    base: String,
    branches: Vec<Branch>,
    base_oid: Option<String>,
    checks_revision: u64,
    /// Per-branch review-record status, aligned with `branches` — whether every
    /// commit a landing would replay carries the record AGENTS.md requires.
    readiness: Vec<record::Readiness>,
    /// Per-branch, aligned with `branches`: what a landing would find there. A
    /// landing rewrites the oids, so the branch's own copies survive on the
    /// remote until its agent rebases, and ancestry — which is all
    /// `%(ahead-behind:)` counts — goes on reporting them as commits to land.
    prospects: Vec<git::Prospect>,
    view: Vec<usize>,
    sel: usize,
    top: usize,
    filter: String,
    editing_filter: bool,
    screen: Screen,
    reviewing: Option<Reviewing>,
    /// Documents made so far, so each review the pane is handed is new.
    documents: u64,
    log: Vec<Line>,
    // Each confirmed cleanup result already owns its git output. Reserve the
    // batch slots before deleting so recording a finished item cannot refuse.
    cleanup_logs: Vec<Vec<Line>>,
    log_title: String,
    log_scroll: usize,
    prompt: Option<Prompt>,
    /// Set when the screen changed under the operator — a confirmation went up,
    /// or an unconfirmed `r` landed and swapped the pane for the log. Either
    /// way the rest of that read was typed against a screen they had not seen,
    /// so the batch stops and the pending input is dropped.
    stale_typeahead: bool,
    /// Branches squash-landed this session. Landing no longer publishes, so
    /// their remote copies are only swept once a push has put the commit
    /// carrying that work on a remote.
    landed: VecDeque<Landed>,
    status: Cow<'static, str>,
    status_style: Style,
    now: i64,
    /// Upstream name and how far the local base trails it. Landing onto a
    /// stale base builds a commit every remote then rejects.
    base_stale: Option<(String, u32)>,
}

impl App {
    pub fn new(git: Git, base: String) -> App {
        App {
            git,
            base,
            branches: Vec::new(),
            base_oid: None,
            checks_revision: 0,
            readiness: Vec::new(),
            prospects: Vec::new(),
            view: Vec::new(),
            sel: 0,
            top: 0,
            filter: String::new(),
            editing_filter: false,
            screen: Screen::List,
            reviewing: None,
            documents: 0,
            log: Vec::new(),
            cleanup_logs: Vec::new(),
            log_title: String::new(),
            log_scroll: 0,
            prompt: None,
            stale_typeahead: false,
            landed: VecDeque::new(),
            status: Cow::Borrowed(""),
            status_style: Style::PLAIN,
            now: now_unix(),
            base_stale: None,
        }
    }

    /// True when the key just handled changed the screen. The event loop drops
    /// the rest of the read batch, so a paste or typeahead can never answer a
    /// prompt the user has not seen — nor act on the pane an unconfirmed
    /// landing just replaced.
    pub fn stale_typeahead(&self) -> bool {
        self.stale_typeahead
    }

    /// Show the branch list again, and drop the rest of the read batch with it.
    ///
    /// `reload`'s own drop is not enough, and the gap is about which FRAME the
    /// operator saw. A push and its sweep, a landing, a delete: each rebuilds
    /// the list while the LOG pane is the thing being drawn, so the frame that
    /// reveals where the rows now are is this keystroke, not the reload. Keys
    /// behind it were aimed at a list last seen before any of that — and since
    /// `D` can now delete without asking, one of them deletes a branch nobody
    /// was looking at. The batch boundary is the operator's typing speed, not
    /// anything this can reason about, so the reveal has to be the line.
    ///
    /// Every return to the list drops, including from the review pane, where
    /// no row can have moved. Knowing which reveals are safe would mean
    /// tracking what the list looked like when it was last drawn, to save a
    /// `q j` somebody has to press twice.
    fn show_list(&mut self) {
        self.screen = Screen::List;
        self.cleanup_logs.clear();
        self.stale_typeahead = true;
    }

    /// Raise a confirmation. The pending typeahead is dropped by `settle_prompt`
    /// once the prompt is actually on screen.
    fn ask(&mut self, prompt: Prompt) {
        self.prompt = Some(prompt);
        self.stale_typeahead = true;
    }

    /// Drop typeahead now that the prompt is on screen. A failure here is fatal
    /// rather than a note: a drain that did not happen leaves the inputs typed
    /// before the prompt to answer it.
    pub fn settle_prompt(&mut self, term: &mut dyn Ui) -> io::Result<()> {
        if !self.stale_typeahead {
            return Ok(());
        }
        self.stale_typeahead = false;
        term.drain_input()
    }

    /// Re-read the branch list. Every row can move, so this is where the
    /// typeahead drop belongs: keys still in the read batch were typed against
    /// the OLD list, and `D` on a row that shifted under the cursor is an
    /// irreversible delete of a branch nobody aimed at. `f`'s `--prune` is the
    /// sharp case — it is the one operation that REMOVES rows, and it is a
    /// network round trip, which is exactly how a batch comes to have keys in
    /// it. Before `D` could delete unasked, a misaimed one raised a misaimed
    /// prompt; the keystroke is what changed, so the drain has to cover every
    /// way the rows move rather than the paths that happened to delete.
    pub fn reload(&mut self, force_checks: bool) -> io::Result<()> {
        let base_oid = self.git.optional_base_oid(&self.base)?;
        let branches = self.git.branches(&self.base, base_oid.as_deref())?;
        if force_checks || base_oid != self.base_oid || branches != self.branches {
            self.base_oid = base_oid;
            self.branches = branches;
            self.checks_revision = self.checks_revision.wrapping_add(1);
            self.readiness.clear();
            self.prospects.clear();
        }
        self.stale_typeahead = true;
        self.base_stale = self.git.base_behind_upstream(&self.base).unwrap_or(None);
        self.now = now_unix();
        self.apply_filter();
        Ok(())
    }

    pub fn git(&self) -> &Git {
        &self.git
    }

    pub fn checks_revision(&self) -> u64 {
        self.checks_revision
    }

    pub fn pending_checks(&self) -> io::Result<Option<CheckJob>> {
        if self.readiness.len() == self.branches.len() {
            return Ok(None);
        }
        let base_oid = self
            .base_oid
            .as_deref()
            .map(|oid| td_alloc::string_in(self.git.admission(), oid))
            .transpose()
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        let mut branches = td_alloc::with_capacity_in(self.git.admission(), self.branches.len())
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        for b in &self.branches {
            let tip = td_alloc::string_in(self.git.admission(), &b.commit)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            td_alloc::push_in(
                self.git.admission(),
                &mut branches,
                BranchInput {
                    tip,
                    counts: b.counts,
                },
            )
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        }
        Ok(Some(CheckJob {
            revision: self.checks_revision,
            base_oid,
            branches,
        }))
    }

    pub fn finish_checks(&mut self, checked: CheckedBranches) -> bool {
        if checked.revision != self.checks_revision {
            return false;
        }
        self.readiness = checked.readiness;
        self.prospects = checked.prospects;
        true
    }

    pub fn is_delete_shortcut(&self, key: Key) -> bool {
        key == Key::Char('D')
            && matches!(self.screen, Screen::List)
            && !self.editing_filter
            && self.prompt.is_none()
    }

    fn apply_filter(&mut self) {
        let needle = self.filter.to_lowercase();
        self.view = self
            .branches
            .iter()
            .enumerate()
            .filter(|(_, b)| needle.is_empty() || b.refname.to_lowercase().contains(&needle))
            .map(|(i, _)| i)
            .collect();
        if self.sel >= self.view.len() {
            self.sel = self.view.len().saturating_sub(1);
        }
    }

    fn note(&mut self, text: impl Into<Cow<'static, str>>, style: Style) {
        self.status = text.into();
        self.status_style = style;
    }

    // ---------------------------------------------------------------- render

    pub fn render(&self, rows: usize, cols: usize) -> Frame {
        let mut f = Frame::new(rows, cols);
        match self.screen {
            Screen::List => self.render_list(&mut f),
            Screen::Review => self.render_review(&mut f),
            Screen::Log => self.render_log(&mut f),
        }
        f
    }

    fn title(&self, f: &mut Frame, text: &str) {
        f.push_text(text, Style::bar(CYAN));
    }

    /// Fill the frame up to its last row, then draw the status/prompt bar.
    fn footer(&self, f: &mut Frame, keys: &str) {
        while f.room() > 1 {
            f.push_blank();
        }
        if let Some(prompt) = &self.prompt {
            let text = match prompt {
                Prompt::Squash => {
                    let name = self.reviewing.as_ref().map_or("?", |r| r.refname.as_str());
                    format!(
                        " land {name} into {} ?  [y] squash into one commit   [n] cancel",
                        self.base
                    )
                }
                Prompt::Conflict => {
                    // Names both, because `d` on a stopped replay aborts the
                    // sequence too — and that moves HEAD, which "reset --hard
                    // HEAD" alone reads as though it would not.
                    " unfinished landing:  [l]/Esc leave it and quit   [d] discard (abort + reset --hard)"
                        .to_string()
                }
                Prompt::Cleanup(_) => {
                    f.push_text(" Delete candidates, including unmerged and -rolling branches?  [y] delete  [n] keep", Style::bar(YELLOW));
                    return;
                }
                Prompt::Delete { short, targets } => {
                    // The bar clips from the right, so it reads warning first,
                    // then WHAT is being deleted and from WHERE. The key hints
                    // are last: they are constant, and the log pane above
                    // carries the full target list either way.
                    let first = targets.first().map(|t| &t.oid);
                    let mixed = targets.iter().any(|t| Some(&t.oid) != first);
                    let where_ = targets
                        .iter()
                        .map(|t| t.remote.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(
                        " NOT VERIFIED AS LANDED.{} delete {short} from {where_} ?  [y] delete  [n] keep",
                        if mixed { " REMOTES DIFFER." } else { "" },
                    )
                }
                Prompt::Sweep { paths } => format!(
                    " remove {} fully landed worktree{} ?  [y] remove  [n] keep",
                    paths.len(),
                    if paths.len() == 1 { "" } else { "s" }
                ),
            };
            f.push_text(&text, Style::bar(YELLOW));
            return;
        }
        if self.editing_filter {
            f.push_text(&format!(" filter: {}_", self.filter), Style::bar(MAGENTA));
            return;
        }
        if self.status.is_empty() {
            // The status row's ground with nothing to report: muted, so the
            // hints read as chrome rather than as a note somebody raised.
            f.push_keys(keys, Style::dim().with_invert(), KEYS_HINT);
        } else {
            f.push_text(
                &format!(" {}", self.status),
                self.status_style.with_invert(),
            );
        }
    }

    fn render_list(&self, f: &mut Frame) {
        let filter_note = if self.filter.is_empty() {
            String::new()
        } else {
            format!("   filter:{}", self.filter)
        };
        let title = format!(
            " td-review   {}   base:{}   {} branch{}{}",
            self.git.repo().display(),
            self.base,
            self.view.len(),
            if self.view.len() == 1 { "" } else { "es" },
            filter_note
        );
        self.title(f, &title);
        if let Some((upstream, n)) = &self.base_stale {
            f.push_text(
                &format!(
                    " {} is {n} commit{} behind {upstream} — merge before landing, or every push will be rejected",
                    self.base,
                    if *n == 1 { "" } else { "s" }
                ),
                Style::bar(YELLOW),
            );
        }

        let name_width = name_column(
            self.view
                .iter()
                .filter_map(|&i| self.branches.get(i))
                .map(|b| &b.refname),
        );
        // One cell per VIEW row, in view order — the order the loop below draws
        // them in, and what lets it read a verdict by position rather than
        // recomputing one.
        let cells: Vec<(Cow<'_, str>, bool)> = self
            .view
            .iter()
            .map(|&i| match self.branches.get(i) {
                Some(_) if self.readiness.get(i).is_none() => (Cow::Borrowed("…"), false),
                Some(b) => {
                    let (label, spent) = ready_cell(
                        b,
                        self.readiness.get(i),
                        self.prospects
                            .get(i)
                            .copied()
                            .unwrap_or(git::Prospect::Outstanding),
                    );
                    (Cow::Owned(label), spent)
                }
                None => (Cow::Borrowed("?"), false),
            })
            .collect();
        // Both measured over the whole view, like the name column beside them,
        // so the width does not change as rows scroll past. Both carry a
        // branch's ahead count, which is unbounded — `10/100!` and `100/1000`
        // are real cells at seven and eight — and a fixed width does not
        // truncate, it shifts every column right of it on that row alone.
        let ready_width = fitted(cells.iter().map(|(label, _)| label.as_ref()), READY_COL);
        // One cell per VIEW row, like `cells` beside it and read the same way:
        // by position, so a row cannot be drawn with another branch's numbers.
        let counts: Vec<String> = self
            .view
            .iter()
            .map(|&i| match self.branches.get(i) {
                Some(b) => counts_cell(
                    b,
                    self.prospects
                        .get(i)
                        .copied()
                        .unwrap_or(git::Prospect::Outstanding),
                ),
                None => "?/?".to_string(),
            })
            .collect();
        let counts_width = fitted(counts.iter().map(String::as_str), COUNTS_COL);

        f.push_text(
            &format!(
                "  {:>4}  {:<ab$}  {:<ready$}  {:<width$}  {}",
                "AGE",
                "A/B",
                "READY",
                "BRANCH",
                "SUBJECT",
                ab = counts_width,
                ready = ready_width,
                width = name_width
            ),
            Style::dim(),
        );

        let height = f.room().saturating_sub(1);
        let top = scroll_top(self.sel, self.top, height);
        f.scrollbar(height, self.view.len(), top);
        if self.view.is_empty() {
            f.push_blank();
            f.push_text("  no branches match", Style::dim());
        }
        for (row, &idx) in self.view.iter().enumerate().skip(top).take(height) {
            let Some(b) = self.branches.get(idx) else {
                continue;
            };
            let selected = row == self.sel;
            // Padded by measured cells, as the name column was sized.
            let (name, cols) = clip_cols(&b.refname, name_width);
            // `cells` was built from `view` in this order, so the miss is only
            // reachable if that stopped being true.
            let (ready, spent) = match cells.get(row) {
                Some((label, spent)) => (label.as_ref(), *spent),
                None => ("", false),
            };
            let text = format!(
                "{} {:>4}  {:<ab$}  {:<ready_w$}  {name}{:pad$}  {}",
                if selected { ">" } else { " " },
                b.age(self.now),
                counts.get(row).map_or("?/?", String::as_str),
                ready,
                "",
                b.subject,
                ab = counts_width,
                ready_w = ready_width,
                pad = name_width.saturating_sub(cols)
            );
            let style = if selected {
                Style::PLAIN.with_invert()
            } else if spent {
                Style::dim()
            } else {
                Style::PLAIN
            };
            f.pick(&b.refname);
            f.push_text(&text, style);
        }
        self.footer(
            f,
            &format!(
                " {KEYS_HINT} · Return review · f/F fetch · p/P push+clean up · / filter · D delete · C cleanup · w worktrees · q quit"
            ),
        );
    }

    fn render_review(&self, f: &mut Frame) {
        let Some(r) = &self.reviewing else {
            self.title(f, " td-review");
            self.footer(f, " q back");
            return;
        };
        self.render_files(f, r);
    }

    fn log_lines(&self) -> impl Iterator<Item = &Line> {
        self.cleanup_logs.iter().flatten().chain(&self.log)
    }

    fn render_log(&self, f: &mut Frame) {
        self.title(f, &format!(" {}", self.log_title));
        let height = f.rows.saturating_sub(2);
        let total = view::wrapped_len(self.log_lines(), f.cols);
        let top = self.log_scroll.min(total.saturating_sub(height));
        f.scrollbar(height, total, top);
        for line in &view::wrap_window(self.log_lines(), f.cols, top, height) {
            f.push(line);
        }
        self.footer(
            f,
            &format!(" {KEYS_HINT} · j/k scroll · q back to branches"),
        );
    }

    // ----------------------------------------------------------------- input

    pub fn handle(&mut self, key: Key, term: &mut dyn Ui) -> io::Result<Flow> {
        self.status = Cow::Borrowed("");
        self.stale_typeahead = false;
        if self.prompt.is_some() {
            return self.handle_prompt(key, term);
        }
        if self.editing_filter {
            self.handle_filter(key);
            return Ok(Flow::Continue);
        }
        match self.screen {
            Screen::List => self.handle_list(key, term),
            Screen::Review => self.handle_review(key, term),
            Screen::Log => {
                match key {
                    Key::Char('q') | Key::Esc | Key::Ctrl('c') => {
                        self.show_list();
                    }
                    _ => {
                        self.log_scroll =
                            scroll_by(self.log_scroll, key, self.log_rows(term), term.size().0);
                    }
                }
                Ok(Flow::Continue)
            }
        }
    }

    fn handle_filter(&mut self, key: Key) {
        match key {
            Key::Char(c) => self.filter.push(c),
            Key::Backspace => {
                self.filter.pop();
            }
            // Leaving the filter is the other way the rows move under the
            // cursor — `Esc` most of all, which restores every row that was
            // hidden. The drop goes HERE and not in `apply_filter`, which runs
            // on each character typed: breaking the batch there would eat the
            // rest of the filter somebody is still typing.
            Key::Enter => {
                self.editing_filter = false;
                self.stale_typeahead = true;
            }
            Key::Esc | Key::Ctrl('c') => {
                self.filter.clear();
                self.editing_filter = false;
                self.stale_typeahead = true;
            }
            _ => return,
        }
        self.apply_filter();
    }

    fn handle_list(&mut self, key: Key, term: &mut dyn Ui) -> io::Result<Flow> {
        // Or a page would step past the last visible row.
        let height = term.size().0.saturating_sub(self.list_chrome()).max(1);
        match key {
            Key::Char('q') | Key::Ctrl('c') => return Ok(Flow::Quit),
            Key::Char('j') | Key::Down => self.sel = step(self.sel, 1, self.view.len()),
            Key::Char('k') | Key::Up => self.sel = self.sel.saturating_sub(1),
            Key::Char('g') | Key::Home => self.sel = 0,
            Key::Char('G') | Key::End => self.sel = self.view.len().saturating_sub(1),
            Key::PageDown | Key::Ctrl('f') | Key::Char(' ') => {
                self.sel = step(self.sel, height, self.view.len())
            }
            Key::PageUp | Key::Ctrl('b') => self.sel = self.sel.saturating_sub(height),
            Key::Char('/') => {
                self.editing_filter = true;
                self.filter.clear();
                self.apply_filter();
            }
            Key::Char('r') => {
                self.reload(true)?;
                self.note("reloaded", Style::fg(GREEN));
            }
            Key::Char('f') => self.fetch(false, term)?,
            Key::Char('F') => self.fetch(true, term)?,
            Key::Char('p') => self.push_base(false, term)?,
            Key::Char('P') => self.push_base(true, term)?,
            Key::Char('D') => {
                if let Some(refname) = self
                    .view
                    .get(self.sel)
                    .and_then(|&i| self.branches.get(i))
                    .map(|b| b.refname.clone())
                {
                    self.log.clear();
                    self.offer_delete(&refname, term)?;
                }
            }
            Key::Char('C') => self.offer_cleanup(term)?,
            Key::Char('w') => {
                self.log.clear();
                self.offer_sweep(term);
            }
            Key::Enter | Key::Char('l') | Key::Right => self.open_review()?,
            _ => {}
        }
        self.top = scroll_top(self.sel, self.top, height);
        Ok(Flow::Continue)
    }

    /// `f` fetches only the base's remote; `F` sweeps every remote. A mirror
    /// that is unreachable would otherwise fail the ordinary refresh.
    fn fetch(&mut self, all: bool, term: &mut dyn Ui) -> io::Result<()> {
        let mut remote = None;
        if !all {
            match self.git.default_remote(&self.base) {
                Ok(DefaultRemote::Remote(name)) => remote = Some(name),
                Ok(DefaultRemote::NoRemotes) => {
                    self.note("no remotes configured", Style::fg(YELLOW));
                    return Ok(());
                }
                Ok(DefaultRemote::Ambiguous) => {
                    self.note(
                        "no default remote — F fetches all of them",
                        Style::fg(YELLOW),
                    );
                    return Ok(());
                }
                // Which remote to fetch is a query, not the fetch: report it
                // like a failed fetch rather than ending the session.
                Err(e) => {
                    self.note(format!("fetch failed: {e}"), Style::fg(RED));
                    return Ok(());
                }
            }
        }
        let (args, what): (Vec<&str>, &str) = match &remote {
            Some(name) => (vec!["fetch", "--prune", "--end-of-options", name], name),
            None => (vec!["fetch", "--all", "--prune"], "all remotes"),
        };
        self.note(format!("fetching {what}…"), Style::fg(YELLOW));
        self.redraw(term)?;
        let fetch = self.git.run(&args)?;
        if fetch.ok {
            self.reload(false)?;
            self.note(format!("fetched {what}"), Style::fg(GREEN));
        } else {
            self.note(format!("fetch failed: {}", fetch.failure()), Style::fg(RED));
        }
        Ok(())
    }

    /// The remotes `p`/`P` would publish to and any the push-all left out, or
    /// `None` having said why there is nothing to publish to. Only `P`
    /// consults `skipPushAll`: `p` asks for one named remote, and naming it is
    /// the whole of the decision, so it can leave nobody out.
    fn push_targets(&mut self, all: bool) -> io::Result<Option<Targets>> {
        if all {
            let t = land::push_all_targets(&self.git)?;
            return Ok(Some((t.targets, t.left_out)));
        }
        let remotes = self.git.remotes()?;
        match self.git.default_remote(&self.base)? {
            DefaultRemote::Remote(name) => Ok(Some((
                remotes.into_iter().filter(|(n, _)| n == &name).collect(),
                Vec::new(),
            ))),
            DefaultRemote::NoRemotes => {
                self.note("no remotes configured", Style::fg(YELLOW));
                Ok(None)
            }
            DefaultRemote::Ambiguous => {
                self.note(
                    "no default remote — P pushes to all of them",
                    Style::fg(YELLOW),
                );
                Ok(None)
            }
        }
    }

    /// Every remote a push-all left out, by name and reason. The line naming
    /// the targets cannot say what is missing from it, so this is the only
    /// record that a remote was not published to — and an unreadable value is
    /// a config error to fix rather than something the operator asked for.
    fn log_left_out(&mut self, left_out: &[(String, land::LeftOut)]) {
        for (name, why) in left_out {
            let style = match why {
                land::LeftOut::OptedOut => Style::dim(),
                land::LeftOut::Unreadable(_) => Style::fg(YELLOW),
            };
            self.log
                .push(Line::new(format!("  {}", why.line(name)), style));
        }
    }

    /// `p` publishes the base to its own remote, `P` to every remote — no
    /// confirmation: the keystroke is the decision. A push carries every local
    /// commit the target lacks, not only the last landing, so the pane records
    /// them per target, and `push_all` still refuses if the base moved since
    /// the commit was read below.
    fn push_base(&mut self, all: bool, term: &mut dyn Ui) -> io::Result<()> {
        let (remotes, left_out) = match self.push_targets(all) {
            Ok(Some(targets)) => targets,
            // push_targets said why on the status bar.
            Ok(None) => return Ok(()),
            // Naming the targets is a query, not the push: report it rather
            // than ending the session.
            Err(e) => {
                self.note(format!("push failed: {e}"), Style::fg(RED));
                return Ok(());
            }
        };
        if pushable(&remotes).is_empty() {
            let why = match (remotes.is_empty(), left_out.is_empty()) {
                (true, true) => "no remotes configured".to_string(),
                // The status bar is one row, so the reason per remote is on the
                // pane below rather than crammed into it.
                (true, false) => "every remote was left out — nothing to push".to_string(),
                _ => format!("every target is marked {} — nothing to push", git::NO_PUSH),
            };
            // Opened for this alone when there is nothing to push: it is the
            // case where WHY matters most, and an unreadable value would
            // otherwise be reported as an opt-out somebody chose.
            if !left_out.is_empty() {
                self.screen = Screen::Log;
                if !self.log.is_empty() {
                    self.log.push(Line::blank());
                }
                self.log_title = format!("not pushing {}", self.base);
                self.log.push(Line::new(
                    format!("not pushing {}: {why}", self.base),
                    Style::fg(YELLOW),
                ));
                self.log_left_out(&left_out);
                self.log_to_end(term);
            }
            self.note(why, Style::fg(YELLOW));
            return Ok(());
        }
        let sha = match self.git.rev_parse(&format!("refs/heads/{}", self.base)) {
            Ok(sha) => sha,
            Err(e) => {
                self.note(format!("push failed: {e}"), Style::fg(RED));
                return Ok(());
            }
        };
        // What went out, per target, ahead of the push's own output — appended,
        // since the landing record above it is worth keeping.
        self.screen = Screen::Log;
        if !self.log.is_empty() {
            self.log.push(Line::blank());
        }
        self.log.push(Line::new(
            format!(
                "pushing {} at {} to: {}",
                self.base,
                land::short(&sha),
                pushable(&remotes).join(", ")
            ),
            Style::fg(CYAN),
        ));
        self.log_left_out(&left_out);
        if let Some((upstream, n)) = &self.base_stale {
            self.log.push(Line::new(
                format!(
                    "{} is {n} commit{} behind {upstream} — {upstream} will reject this push",
                    self.base,
                    if *n == 1 { "" } else { "s" }
                ),
                Style::fg(RED).with_bold(),
            ));
        }
        // Per target, since they need not be level. What each remote holds is
        // read from its tracking ref, so it is only true as of the last fetch.
        self.log.push(Line::new(
            "what each target lacks, as of the last fetch:",
            Style::dim(),
        ));
        for name in pushable(&remotes) {
            let lines = match self.git.unpushed_to(name, &self.base) {
                Ok(Some(commits)) if commits.is_empty() => {
                    vec![Line::new(
                        format!("  {name} is already at this commit"),
                        Style::dim(),
                    )]
                }
                Ok(Some(commits)) => {
                    let mut lines = vec![Line::new(
                        format!(
                            "  {name} lacks {} commit{}:",
                            commits.len(),
                            if commits.len() == 1 { "" } else { "s" }
                        ),
                        Style::fg(YELLOW),
                    )];
                    // Capped: a mirror thousands of commits behind would push
                    // the header off the pane, and the count above is the fact
                    // that matters.
                    lines.extend(
                        commits
                            .iter()
                            .take(SHOWN_COMMITS)
                            .map(|c| Line::new(format!("    {c}"), Style::fg(YELLOW))),
                    );
                    if let Some(rest) = commits.len().checked_sub(SHOWN_COMMITS).filter(|n| *n > 0)
                    {
                        lines.push(Line::new(format!("    …and {rest} more"), Style::dim()));
                    }
                    lines
                }
                // An empty list must never stand in for an unanswered question.
                Ok(None) => vec![Line::new(
                    format!("  no {name}/{} here — cannot say what it lacks", self.base),
                    Style::fg(YELLOW),
                )],
                Err(e) => vec![Line::new(
                    format!("  {name}: could not say what it lacks ({e})"),
                    Style::fg(YELLOW),
                )],
            };
            self.log.extend(lines);
        }
        self.log_scroll = 0;
        self.log_to_end(term);
        self.run_push(&remotes, &sha, term)
    }

    fn handle_review(&mut self, key: Key, term: &mut dyn Ui) -> io::Result<Flow> {
        if let Some(review) = self.reviewing.as_mut() {
            if review.files.focused() && matches!(key, Key::Char('s' | 'r')) {
                self.note(
                    "Press a for All files to land the whole branch",
                    Style::fg(YELLOW),
                );
                return Ok(Flow::Continue);
            }
            if let Some(drain) = review.files.key(key, term.size().0) {
                self.stale_typeahead = drain;
                return Ok(Flow::Continue);
            }
        }
        match key {
            Key::Char('q') | Key::Esc | Key::Char('h') | Key::Left => {
                self.show_list();
            }
            // No pager: the window is no terminal to hand one, and the pane
            // is the whole diff. `p` stays unbound here rather than taking
            // the list's push.
            Key::Char('s') => self.ask_squash(),
            // No confirmation, as `p` and `P` have none: the keystroke is the
            // decision. What `r` can do is bounded before it starts — it only
            // ever adds the branch's own commits, it refuses unless the result
            // is the tree this pane diffed, and it undoes itself on anything
            // else — and it publishes nothing, so `p` remains the step that
            // leaves this machine.
            Key::Char('r') => self.rebase_now(term)?,
            // The window's pane scrolls, selects and copies (`C-c`) itself.
            _ => {}
        }
        Ok(Flow::Continue)
    }

    /// `r` on the review: land it rebased, unless there is nothing to land.
    fn rebase_now(&mut self, term: &mut dyn Ui) -> io::Result<()> {
        if !self.refused_as_empty() {
            self.run_land(Mode::Rebase, term)?;
            // The pane those keys were aimed at is now the log, where
            // `q` goes to the list and `p` there publishes without
            // asking. `s` gets this from its confirmation; `r` has to
            // take it here, or removing the prompt would have made
            // `r q p` a way to publish nothing was ever confirmed.
            self.stale_typeahead = true;
        }
        Ok(())
    }

    /// True when the pane has nothing to land — which neither mode can do
    /// anything with. Says so on the status bar, since the key would otherwise
    /// look ignored.
    fn refused_as_empty(&mut self) -> bool {
        let empty = self.reviewing.as_ref().is_some_and(|r| r.empty);
        if empty {
            self.note(
                "nothing to land: this branch changes nothing on top of the base",
                Style::fg(RED),
            );
        }
        empty
    }

    /// Raise the squash landing's confirmation. `r` has none — see its arm.
    fn ask_squash(&mut self) {
        if !self.refused_as_empty() {
            self.ask(Prompt::Squash);
        }
    }

    /// Run one read batch. A confirmation must be answered by a keystroke typed
    /// after it was seen, so the rest of the batch that raised one is dropped.
    pub fn feed(&mut self, keys: Vec<Key>, term: &mut dyn Ui) -> io::Result<Flow> {
        for key in keys {
            if matches!(self.handle(key, term)?, Flow::Quit) {
                return Ok(Flow::Quit);
            }
            if self.stale_typeahead() {
                break;
            }
        }
        Ok(Flow::Continue)
    }

    /// A press on the list row showing `refname` in the frame it was made
    /// on: it selects that branch, and `double` — the second press of a double
    /// click on the same row — reviews it, as Enter does. Read by name rather
    /// than by position, because the list can have scrolled, filtered or been
    /// laid out again since that frame was drawn; a branch no longer listed is
    /// nothing. Review rows carry document-scoped file choices instead.
    /// A press answers no prompt. One
    /// under the filter's bar ends the editing, as Enter would, so the review
    /// a double click opens takes its keys.
    pub fn pick(&mut self, refname: &str, double: bool, rows: usize) -> io::Result<()> {
        if self.prompt.is_none() && matches!(self.screen, Screen::Review) {
            if let Some(drain) = self
                .reviewing
                .as_mut()
                .and_then(|r| r.file_pick(refname, rows))
            {
                self.status = Cow::Borrowed("");
                self.stale_typeahead |= drain;
            }
            return Ok(());
        }
        if self.prompt.is_some() || !matches!(self.screen, Screen::List) {
            return Ok(());
        }
        let Some(index) = self
            .view
            .iter()
            .position(|&i| self.branches.get(i).is_some_and(|b| b.refname == refname))
        else {
            return Ok(());
        };
        if self.editing_filter {
            self.editing_filter = false;
            self.stale_typeahead = true;
        }
        self.status = Cow::Borrowed("");
        self.sel = index;
        let height = rows.saturating_sub(self.list_chrome()).max(1);
        self.top = scroll_top(self.sel, self.top, height);
        if double {
            self.open_review()?;
        }
        Ok(())
    }

    /// Wheel travel of `delta` rows (down is positive) over a `rows` by
    /// `cols` frame: the list's selection moves, a pane scrolls. A wheel
    /// answers nothing, so over a delete or a sweep it scrolls the plan, as
    /// `j` and `k` do, and over the other prompts it does nothing at all.
    pub fn wheel(&mut self, delta: isize, rows: usize, cols: usize) {
        let by = |at: usize, total: usize| {
            let height = rows.saturating_sub(2).max(1);
            let at = if delta < 0 {
                at.saturating_sub(delta.unsigned_abs())
            } else {
                at.saturating_add(delta.unsigned_abs())
            };
            at.min(total.saturating_sub(height))
        };
        match (&self.prompt, &self.screen) {
            (Some(Prompt::Delete { .. } | Prompt::Sweep { .. } | Prompt::Cleanup(_)), _)
            | (None, Screen::Log) => {
                self.log_scroll = by(self.log_scroll, view::wrapped_len(self.log_lines(), cols));
            }
            (Some(_), _) => {}
            (None, Screen::List) => {
                let height = rows.saturating_sub(self.list_chrome()).max(1);
                self.sel = if delta < 0 {
                    self.sel.saturating_sub(delta.unsigned_abs())
                } else {
                    step(self.sel, delta.unsigned_abs(), self.view.len())
                };
                self.top = scroll_top(self.sel, self.top, height);
            }
            // The window's pane scrolls under the wheel itself.
            (None, Screen::Review) => {
                if let Some(r) = self.reviewing.as_mut() {
                    r.files.wheel(delta, rows);
                }
            }
        }
    }

    /// Rows the log takes, wrapped to the window.
    fn log_rows(&self, term: &dyn Ui) -> usize {
        view::wrapped_len(self.log_lines(), term.size().1)
    }

    /// Rows the list's frame spends on anything but branches: title, column
    /// header and status bar, plus the stale-base banner when it is drawn.
    fn list_chrome(&self) -> usize {
        if self.base_stale.is_some() {
            4
        } else {
            3
        }
    }

    fn handle_prompt(&mut self, key: Key, term: &mut dyn Ui) -> io::Result<Flow> {
        match self.prompt {
            Some(Prompt::Squash) => match key {
                Key::Char('y') | Key::Char('Y') => {
                    self.prompt = None;
                    self.run_land(Mode::Squash, term)?;
                }
                _ => {
                    self.prompt = None;
                    self.note("cancelled", Style::dim());
                }
            },
            // Scrolling the plan is not answering it: the pane lists every
            // remote the delete would reach, and that can be longer than the
            // screen.
            Some(Prompt::Delete { .. } | Prompt::Sweep { .. } | Prompt::Cleanup(_))
                if is_scroll(key) =>
            {
                self.log_scroll =
                    scroll_by(self.log_scroll, key, self.log_rows(term), term.size().0);
            }
            Some(Prompt::Delete { .. }) => {
                let Some(Prompt::Delete { short, targets }) = self.prompt.take() else {
                    return Ok(Flow::Continue);
                };
                // Anything that is not a yes keeps the branch: the safe reading
                // of an ambiguous answer to an irreversible delete is "no".
                match key {
                    Key::Char('y') | Key::Char('Y') => self.run_delete(&short, &targets, term)?,
                    _ => {
                        // The pane still says what the delete would have done,
                        // so it has to carry the record of what was kept.
                        self.log
                            .push(Line::new(format!("kept {short}"), Style::dim()));
                        self.log_to_end(term);
                        self.note(format!("kept {short}"), Style::dim());
                    }
                }
            }
            Some(Prompt::Cleanup(_)) => {
                let Some(Prompt::Cleanup(plan)) = self.prompt.take() else {
                    return Ok(Flow::Continue);
                };
                if matches!(key, Key::Char('y') | Key::Char('Y')) {
                    self.run_cleanup(&plan, term)?;
                } else {
                    self.note("kept every branch", Style::dim());
                }
            }
            Some(Prompt::Sweep { .. }) => {
                let Some(Prompt::Sweep { paths }) = self.prompt.take() else {
                    return Ok(Flow::Continue);
                };
                match key {
                    Key::Char('y') | Key::Char('Y') => self.run_sweep(&paths, term)?,
                    _ => {
                        self.log
                            .push(Line::new("kept every worktree", Style::dim()));
                        self.log_to_end(term);
                        self.note("kept every worktree", Style::dim());
                    }
                }
            }
            Some(Prompt::Conflict) => match key {
                Key::Char('d') | Key::Char('D') => {
                    self.prompt = None;
                    let lines = land::discard(&self.git)?;
                    self.log.extend(lines);
                    self.log_to_end(term);
                }
                // Esc means "leave it" too, and so does closing the window:
                // `d` and `l` must not be the ONLY ways out of this prompt,
                // and the safe one must not need a guess.
                Key::Char('l') | Key::Char('L') | Key::Esc => return Ok(Flow::Quit),
                _ => {}
            },
            None => {}
        }
        Ok(Flow::Continue)
    }

    // ---------------------------------------------------------------- actions

    fn redraw(&self, term: &mut dyn Ui) -> io::Result<()> {
        let (rows, cols) = term.size();
        term.draw(self.render(rows, cols))
    }

    /// Park the log's tail against the bottom of the pane, the way a terminal
    /// does — the outcome of a step is the line that matters.
    fn log_to_end(&mut self, term: &dyn Ui) {
        let height = term.size().0.saturating_sub(2);
        self.log_scroll = self.log_rows(term).saturating_sub(height);
    }

    fn open_review(&mut self) -> io::Result<()> {
        let Some(&idx) = self.view.get(self.sel) else {
            return Ok(());
        };
        let Some(branch) = self.branches.get(idx) else {
            return Ok(());
        };
        let refname = td_alloc::string_in(self.git.admission(), &branch.refname)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        let preview = match land::preview(&self.git, &self.base, &refname) {
            Ok(p) => p,
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory => return Err(e),
            Err(e) => {
                let text = td_alloc::format_in(self.git.admission(), format_args!("{e}"))
                    .map_err(|_| io::ErrorKind::OutOfMemory)?;
                self.note(text, Style::fg(RED));
                return Ok(());
            }
        };
        let empty = preview.is_empty();
        let lines = preview_lines(branch, &preview, &self.base, self.now);
        self.documents = self.documents.saturating_add(1);
        let document = Arc::new(Document::new(self.documents, &lines));
        let files = files::Files::index(
            &document,
            preview.diff.lines().count(),
            self.git.admission(),
        )?;
        self.reviewing = Some(Reviewing {
            refname,
            oid: preview.branch_oid.clone(),
            base_oid: preview.base_oid.clone(),
            document,
            files,
            empty,
        });
        self.screen = Screen::Review;
        Ok(())
    }

    fn run_land(&mut self, mode: Mode, term: &mut dyn Ui) -> io::Result<()> {
        let Some((refname, oid, base_oid)) = self
            .reviewing
            .as_ref()
            .map(|r| (r.refname.clone(), r.oid.clone(), r.base_oid.clone()))
        else {
            return Ok(());
        };
        self.log_title = format!("landing {refname} into {} ({})", self.base, mode.verb());
        let doing = match mode {
            Mode::Squash => "squashing",
            Mode::Rebase => "replaying",
        };
        self.log = vec![Line::new(
            format!("{doing} {refname} onto {}…", self.base),
            Style::fg(YELLOW),
        )];
        self.log_scroll = 0;
        self.screen = Screen::Log;
        self.redraw(term)?;

        let landing = land::land(
            &self.git,
            &self.base,
            &refname,
            mode,
            Some(&oid),
            Some(&base_oid),
        )?;
        self.log = landing.log;
        self.log_to_end(term);
        match landing.outcome {
            Outcome::Committed { sha } => {
                self.log.push(Line::new(
                    format!(
                        "landed {} on {} — nothing published yet",
                        land::short(&sha),
                        self.base
                    ),
                    Style::fg(GREEN).with_bold(),
                ));
                // Named here because p asks nothing once pressed: what it will
                // do has to be readable before it is pressed. The short name,
                // and "the remotes it reaches": the sweep matches by branch
                // NAME across every remote the push got to, not just the one
                // this refname happens to be qualified by.
                let names = self.git.remote_names().unwrap_or_default();
                let (_, short) = git::split_remote(&refname, &names);
                let rolling = git::is_rolling(short);
                self.log.push(Line::new(
                    if rolling {
                        // Said HERE rather than at push time: this pane is what
                        // the integrator reads before pressing p, and promising
                        // a delete that the sweep will decline is worse than
                        // saying now that a rolling branch is kept.
                        format!(
                            "q then p pushes {} to its remote (P: every remote); {short} is a \
                             rolling branch and is kept",
                            self.base
                        )
                    } else {
                        format!(
                            "q then p pushes {} to its remote (P: every remote) and deletes \
                             {short} from the remotes it reaches",
                            self.base
                        )
                    },
                    Style::fg(CYAN),
                ));
                // The branch's remote copies stay put until a push publishes
                // the commit that now carries their work — and a rolling branch
                // never joins the queue at all: it is never deleted, so an entry
                // for it would be re-popped and re-checked by every later push
                // in the session, for ever.
                if !rolling {
                    self.landed.push_back(Landed {
                        refname,
                        oid,
                        sha: sha.clone(),
                    });
                }
                self.log_to_end(term);
                // A listing hiccup must not close the window after a good land.
                self.refresh_quietly();
            }
            // Both leave work in the index or tree, so both need the bail-out.
            Outcome::Conflict | Outcome::Failed(_) => {
                if self
                    .git
                    .dirty_entries()
                    .map(|d| !d.is_empty())
                    .unwrap_or(true)
                {
                    self.ask(Prompt::Conflict);
                }
            }
            Outcome::Nothing | Outcome::Blocked(_) => {}
        }
        Ok(())
    }

    fn run_push(
        &mut self,
        remotes: &[(String, String)],
        sha: &str,
        term: &mut dyn Ui,
    ) -> io::Result<()> {
        self.log_title = format!("pushing {}", self.base);
        self.log.push(Line::new(
            format!("pushing {} to {}…", self.base, pushable(remotes).join(", ")),
            Style::fg(YELLOW),
        ));
        self.log_to_end(term);
        self.redraw(term)?;

        let mut pushed = land::push_all(&self.git, &self.base, sha, remotes)?;
        let (all_ok, count) = (pushed.all_ok, pushed.count());
        self.log.extend(std::mem::take(&mut pushed.log));
        self.log.push(match (all_ok, count) {
            (true, 0) => Line::new(
                "no remote was eligible — nothing was published",
                Style::fg(YELLOW).with_bold(),
            ),
            (true, n) => Line::new(
                format!(
                    "published {} to {n} remote{}",
                    self.base,
                    if n == 1 { "" } else { "s" }
                ),
                Style::fg(GREEN).with_bold(),
            ),
            (false, 0) => Line::new(
                "every remote rejected the push — the commits are still local",
                Style::fg(RED).with_bold(),
            ),
            // Published somewhere, so "still local" would be a lie — and the
            // sweep still runs, over those remotes alone.
            (false, n) => Line::new(
                format!("published to {n}, but some remotes rejected the push"),
                Style::fg(RED).with_bold(),
            ),
        });
        self.log_to_end(term);
        // A listing hiccup must not close the window after a successful push.
        self.refresh_quietly();
        // Only sweep once the work is genuinely published somewhere, and only
        // over the remotes the push actually reached — a mirror that rejected
        // it must not lose the branch, but the ones that took it are done with
        // theirs.
        if !pushed.reached.is_empty() {
            self.sweep_landed(sha, &pushed.reached, term)?;
        }
        Ok(())
    }

    /// Delete every branch landed this session that this push published, from
    /// the remotes it reached. Unconfirmed, because each delete is already
    /// pinned four ways: the branch was landed here, the pushed commit contains
    /// that landing, the remote copy is still at the tip that was reviewed
    /// (`delete_plan`'s `landed_oid`), and the delete itself rides a lease on
    /// that oid. Anything that fails a check keeps its branch.
    fn sweep_landed(&mut self, sha: &str, reached: &[String], term: &mut dyn Ui) -> io::Result<()> {
        // Bounded by the queue length: an entry this push did not publish goes
        // back for a later one rather than being dropped unswept.
        for _ in 0..self.landed.len() {
            let Some(entry) = self.landed.pop_front() else {
                break;
            };
            // Only a push carrying the commit that took over the branch's work
            // clears it for deletion: HEAD can have been rebuilt since.
            if self.git.contains(sha, &entry.sha).unwrap_or(false) {
                self.delete_landed(&entry, reached, term)?;
            }
            // Requeued while any remote still has it: a mirror this push did
            // not reach, or a delete the remote refused, is for a later push.
            // An unanswerable git requeues too — a transient failure must not
            // be what makes a pending cleanup disappear for the session.
            if self
                .landed_plan(&entry, None)
                .map_or(true, |(_, t, _)| !t.is_empty())
            {
                self.landed.push_back(entry);
            }
        }
        Ok(())
    }

    /// Delete one landed branch from the remotes `reached` names, recording on
    /// the pane both what went and what was left alone.
    fn delete_landed(
        &mut self,
        entry: &Landed,
        reached: &[String],
        term: &mut dyn Ui,
    ) -> io::Result<()> {
        // A plan we cannot compute is not a plan to delete anything — but it is
        // a query, so it is downgraded to a line rather than ending the session
        // after a good push, and it must not be a SILENT skip: the pane just
        // promised this delete, and nothing else would say it did not happen.
        let (short, targets, diverged) = match self.landed_plan(entry, Some(reached)) {
            Ok(plan) => plan,
            Err(e) => {
                self.log.push(Line::new(
                    format!("could not check {}: {e} — left alone", entry.refname),
                    Style::fg(YELLOW),
                ));
                self.log_to_end(term);
                return Ok(());
            }
        };
        // Belt and braces: a rolling branch no longer enters the queue, so this
        // is for any other caller. Deleting one would take the working branch
        // out from under a workstream that is still going. `D` still deletes on
        // request — an explicit ask is an explicit ask.
        if git::is_rolling(&short) {
            self.log.push(Line::new(
                format!("{short} is a rolling branch — kept"),
                Style::dim(),
            ));
            self.log_to_end(term);
            return Ok(());
        }
        // Before the early return, not after: a branch every reached remote has
        // moved off is left alone AND dropped from the queue, so this line is
        // the only thing that will ever say why — and nothing is confirmed now
        // that would have shown it.
        for d in &diverged {
            self.log.push(Line::new(
                format!("{}/{short} is not the landed commit — left alone", d.remote),
                Style::fg(YELLOW),
            ));
        }
        if targets.is_empty() {
            self.log_to_end(term);
            return Ok(());
        }
        self.run_delete(&short, &targets, term)
    }

    /// What deleting a landed branch would touch: its short name, the remotes
    /// carrying it at the tip the landing took, and those that have moved past
    /// it. `only` limits which remotes are considered.
    fn landed_plan(
        &self,
        entry: &Landed,
        only: Option<&[String]>,
    ) -> io::Result<(String, Vec<land::DeleteTarget>, Vec<land::DeleteTarget>)> {
        let names = self.git.remote_names()?;
        let (_, short) = git::split_remote(&entry.refname, &names);
        let (targets, diverged) = land::delete_plan(&self.git, short, only, Some(&entry.oid))?;
        Ok((short.to_string(), targets, diverged))
    }

    /// The `D` key: delete `refname` from the remotes that actually carry it —
    /// the remote its own row names, and no other. Silent when none of them do.
    ///
    /// Confirmed only when the branch has something to lose: when the REMOTE
    /// about to lose the ref already carries every commit that ref is carrying,
    /// deleting it is the tidy-up after a landing, which is why the post-push
    /// sweep does it unasked already. A branch with commits of its own still
    /// asks, and so does one this cannot answer for — an unknown is read as
    /// "there is something here", since the delete is irreversible for anyone
    /// who has not fetched it.
    ///
    /// Every half of that is narrower than it could be, and deliberately. It is
    /// asked of the OIDS a delete removes rather than of the A column it mostly
    /// agrees with: `0` there means a LANDING would take nothing, which is also
    /// true of a branch whose commits change nothing net, and those commits
    /// exist on no other ref. It is asked of each remote's OWN copy of the base
    /// rather than of the local one, because a landing that has not been pushed
    /// yet leaves the local base carrying the work and every remote still
    /// holding the branch as the only published copy of it — `run_push`'s rule
    /// for the sweep this cites as its precedent, so it has to be this one's.
    /// It is refused outright where a push would not reach the repository the
    /// tracking refs describe, since then no ref read here says anything about
    /// what the delete lands on, and refused before any of it where a graft
    /// file or a shallow clone has rewritten the parents every one of these
    /// answers is computed from. And the base it finally rests on is confirmed
    /// with the REMOTE rather than with the ref recording what that remote last
    /// said, because a lease covers the branch going away and nothing covers
    /// the base — see `delete_takes_nothing`.
    ///
    /// So the cell can read `0` on a row that still stops to ask, and never the
    /// other way about.
    fn offer_delete(&mut self, refname: &str, term: &mut dyn Ui) -> io::Result<()> {
        let remotes = self.git.remote_names().unwrap_or_default();
        let (named, short) = git::split_remote(refname, &remotes);
        let short = short.to_string();
        if short.is_empty() {
            return Ok(());
        }
        if short == self.base {
            self.note("refusing to delete the base branch", Style::fg(RED));
            return Ok(());
        }
        let only = named.map(|n| vec![n.to_string()]);
        let (targets, _) = match land::delete_plan(&self.git, &short, only.as_deref(), None) {
            Ok(t) => t,
            Err(e) => {
                self.note(format!("{e}"), Style::fg(RED));
                return Ok(());
            }
        };
        if targets.is_empty() {
            self.note(format!("no pushable remote carries {short}"), Style::dim());
            return Ok(());
        }
        // The row's own cell is the first conjunct, and it is the only one that
        // is a promise to a PERSON rather than to git: a number in the A column
        // means a prompt. It is local and as old as the last reload where the
        // proof below is neither, so it is an extra condition rather than the
        // rule — it can only ever ask more. What it catches is a landing
        // published by somebody ELSE: the remote's base carries the branch and
        // this repo's does not, so nothing would be lost, and a row reading
        // `1/0` would still have vanished unasked.
        //
        // Then every target, because a delete reaches them all, and fail-closed:
        // a question git declines is not a proof.
        let cell_reads_zero = self
            .view
            .get(self.sel)
            .and_then(|&i| self.branches.get(i).zip(self.prospects.get(i)))
            .is_some_and(|(b, &p)| {
                // The row's own TIP as well as its name. `targets` were re-read
                // a line ago and the row is as old as the last reload, so on a
                // repo several agents fetch in — one `.git`, shared refs — the
                // cell can describe an oid that is no longer the one about to
                // go. A refname match does not notice; this does.
                b.refname == refname
                    && takes_nothing(b, p)
                    && targets.iter().all(|t| t.oid == b.commit)
            });
        self.screen = Screen::Log;
        self.log_title = format!("delete {short}?");
        // The proof runs only where the row has not already settled the matter,
        // and the pane says it is running only where it is: it ends in an
        // `ls-remote`, and this used to be a local key, so with the previous
        // frame still on screen an unreachable remote is a window that has
        // stopped answering its keys. Every other network step here says what
        // it is doing first, and none of them says it when it is doing
        // nothing.
        //
        // Each target's proof is then KEPT rather than recomputed for the
        // record: it is the base oid this actually held against, and re-reading
        // the ref to print it would name whatever it had become. Every refusal
        // gets a line, because the alternative is a pane that announced a check
        // and then explains none of what it found.
        let mut proofs: Vec<String> = Vec::with_capacity(targets.len());
        if cell_reads_zero {
            self.log.push(Line::new(
                format!("checking what deleting {short} takes…"),
                Style::dim(),
            ));
            self.log_to_end(term);
            self.redraw(term)?;
            for t in &targets {
                let refusal = match self.delete_takes_nothing(t) {
                    Ok(Proof::Carried(base)) => {
                        proofs.push(base);
                        continue;
                    }
                    Ok(Proof::Refused(why)) => format!("  {}: {why}", t.remote),
                    Err(e) => format!("  {}: could not be checked ({e})", t.remote),
                };
                self.log.push(Line::new(refusal, Style::fg(YELLOW)));
                break;
            }
        } else {
            // The cell's own veto says why too. It is the commonest reason
            // there is a prompt at all — an ordinary unlanded branch — and
            // saying nothing there would leave the pane explaining every
            // refusal but the usual one.
            let row = self
                .view
                .get(self.sel)
                .and_then(|&i| Some((self.branches.get(i)?, self.prospects.get(i))));
            let why = match row {
                Some((b, _)) if b.refname != refname => {
                    "this row is not the branch that was aimed at"
                }
                Some((_, None)) => "this row's branch checks are still running",
                Some((b, Some(&p))) if !takes_nothing(b, p) => {
                    "this row still counts commits the base does not carry"
                }
                Some(_) => "this row describes a commit that is no longer the branch's tip",
                None => "there is no row here to check it against",
            };
            self.log
                .push(Line::new(format!("  {why}"), Style::fg(YELLOW)));
        }
        let may_skip_prompt = cell_reads_zero && proofs.len() == targets.len();
        // The prompt bar is one clipped row, so the pane must carry the record
        // of what is deleted. Both paths write it; for the unconfirmed one it
        // is the only record there will be, so it says what was deleted and
        // why it was not asked.
        self.log.push(Line::new(
            if may_skip_prompt {
                format!("{short} carries nothing already published — deleting from:")
            } else {
                format!("will delete {short} from:")
            },
            Style::fg(CYAN),
        ));
        // Indexed rather than zipped: `proofs` stops at the first target that
        // could not be proved, and a zip would then drop the remaining targets
        // from the plan — the half of the pane that says what is about to go.
        for (i, t) in targets.iter().enumerate() {
            let vouched = match proofs.get(i).map(String::as_str) {
                Some(base) => {
                    format!(
                        ", carried by {}/{} at {}",
                        t.remote,
                        self.base,
                        land::short(base)
                    )
                }
                None => String::new(),
            };
            self.log.push(Line::new(
                format!("  {} at {}{vouched}", t.remote, land::short(&t.oid)),
                Style::dim(),
            ));
        }
        self.log_to_end(term);
        if may_skip_prompt {
            // The drain `ask` would have set is `run_delete`'s, which every
            // path to a delete goes through.
            return self.run_delete(&short, &targets, term);
        }
        self.ask(Prompt::Delete { short, targets });
        Ok(())
    }

    /// Whether deleting `t` provably takes nothing from the remote it names —
    /// the proof `offer_delete` may skip its confirmation on, per that doc.
    ///
    /// Ordered cheapest first, and the ordering is load-bearing rather than
    /// tidy: the last question is a NETWORK round trip, so it is asked only
    /// where everything local has already agreed the delete would go unasked.
    /// A branch with work of its own costs no more than it did.
    fn delete_takes_nothing(&self, t: &land::DeleteTarget) -> io::Result<Proof> {
        // Before anything asks git about ancestry, whether git's answers are
        // about the repository at all: a graft file or a shallow clone rewrites
        // the parents every proof below is built on, and `--no-replace-objects`
        // covers neither.
        if self.git.graph_is_rewritten()? {
            return Ok(Proof::Refused(
                "this repository's history is grafted or shallow",
            ));
        }
        if !self.git.push_reaches_fetch_url(&t.remote)? {
            return Ok(Proof::Refused(
                "a push would not reach the repository this read",
            ));
        }
        let Some(tracked) = self.git.remote_branch_oid(&t.remote, &self.base)? else {
            return Ok(Proof::Refused("no copy of the base here"));
        };
        if !self.git.carries_nothing_new(&tracked, &t.oid)? {
            return Ok(Proof::Refused("it carries commits that base does not"));
        }
        // Everything above stands on a ref recording what the remote said at
        // the last FETCH, and the delete's lease does not cover it: it pins
        // the branch going away, never the base that has to carry its work
        // instead. So the base is asked of the remote itself, and must be the
        // very commit just proved against — rewound, replaced, gone, or merely
        // moved ON all ask.
        //
        // Accepting a base that had moved FORWARD was written and taken out:
        // `ls-remote` does not fetch what it names, so the ancestry check for
        // it could almost never run, and an arm that never runs in the one
        // function whose job is preventing data loss is worse than a rule with
        // one. A fetch makes it the ordinary case again.
        //
        // This narrows a race rather than closing it. There is no leasing a
        // ref that is not being written, so a base rewound between here and
        // the push is still taken; what this buys is a window of one round
        // trip where it was "since the last fetch".
        let Some(live) = self.git.live_remote_branch_oid(&t.remote, &self.base)? else {
            return Ok(Proof::Refused("the remote has no base branch"));
        };
        // The oid goes back to the caller rather than a bare yes, so the pane
        // records the base this actually held against. Re-reading the ref to
        // print it would name whatever it had become by then, which on a repo
        // several agents fetch in is not the same question.
        if live != tracked {
            return Ok(Proof::Refused(
                "the remote's base has moved since the last fetch",
            ));
        }
        Ok(Proof::Carried(tracked))
    }

    fn offer_cleanup(&mut self, term: &mut dyn Ui) -> io::Result<()> {
        self.log_title = td_alloc::string_in(
            self.git.admission(),
            "Remote branches older than seven days",
        )
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
        self.screen = Screen::Log;
        self.log.clear();
        self.cleanup_logs.clear();
        self.log_scroll = 0;
        self.note("Checking remote branches…", Style::dim());
        self.redraw(term)?;
        let plan = match cleanup::plan(self.git.admission(), &self.git, &self.base, now_unix()) {
            Ok(plan) => plan,
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory => return Err(e),
            Err(e) => {
                let msg =
                    td_alloc::format_in(self.git.admission(), format_args!("Cleanup failed: {e}"))
                        .map_err(|_| io::ErrorKind::OutOfMemory)?;
                self.note(msg, Style::fg(RED));
                return Ok(());
            }
        };
        for warning in plan.warnings {
            td_alloc::push_in(
                self.git.admission(),
                &mut self.log,
                Line::new(warning, Style::fg(YELLOW)),
            )
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        }
        for item in &plan.candidates {
            let text = td_alloc::format_in(
                self.git.admission(),
                format_args!("{}/{}  {}", item.target.remote, item.short, item.target.oid),
            )
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
            td_alloc::push_in(
                self.git.admission(),
                &mut self.log,
                Line::new(text, Style::fg(YELLOW)),
            )
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        }
        if plan.candidates.is_empty() {
            self.note("No remote branches eligible for cleanup.", Style::dim());
        } else {
            self.ask(Prompt::Cleanup(plan.candidates));
        }
        Ok(())
    }

    fn run_cleanup(&mut self, plan: &[cleanup::Candidate], term: &mut dyn Ui) -> io::Result<()> {
        let slots = plan
            .len()
            .checked_add(1)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        td_alloc::reserve_vec(self.git.admission(), &mut self.cleanup_logs, slots)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        td_alloc::push_in(
            self.git.admission(),
            &mut self.cleanup_logs,
            std::mem::take(&mut self.log),
        )
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
        self.note("Deleting listed branches…", Style::fg(YELLOW));
        self.redraw(term)?;
        let mut all_ok = true;
        for item in plan {
            let result = item.delete(&self.git, &self.base)?;
            all_ok &= result.all_ok;
            td_alloc::push_in(self.git.admission(), &mut self.cleanup_logs, result.log)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
        }
        self.log_to_end(term);
        if all_ok {
            self.note("Deleted listed branches.", Style::fg(GREEN));
        } else {
            self.note("Some branch deletions failed.", Style::fg(RED));
        }
        self.refresh_quietly();
        Ok(())
    }

    /// Raise the worktree sweep (`w`): list every worktree with the reason it is
    /// kept or removed, and confirm. Removal deletes a directory somebody may be
    /// working in, so the pane shows the whole plan and the prompt pins it.
    fn offer_sweep(&mut self, term: &mut dyn Ui) {
        let planned = match worktrees::plan(&self.git, &self.base) {
            Ok(p) => p,
            Err(e) => return self.note(format!("{e}"), Style::fg(RED)),
        };
        self.screen = Screen::Log;
        self.log_title = "worktrees".to_string();
        let mut paths = Vec::new();
        for p in &planned {
            match &p.verdict {
                worktrees::Verdict::Remove => {
                    paths.push(p.worktree.path.clone());
                    self.log.push(Line::new(
                        format!("remove  {}", p.worktree.path),
                        Style::fg(YELLOW),
                    ));
                }
                worktrees::Verdict::Keep(why) => self.log.push(Line::new(
                    format!("keep    {}  ({why})", p.worktree.path),
                    Style::dim(),
                )),
            }
        }
        self.log_to_end(term);
        if paths.is_empty() {
            return self.note("no worktree to sweep", Style::dim());
        }
        self.ask(Prompt::Sweep { paths })
    }

    fn run_sweep(&mut self, paths: &[String], term: &mut dyn Ui) -> io::Result<()> {
        self.log_title = "removing worktrees".to_string();
        self.screen = Screen::Log;
        self.log_to_end(term);
        self.redraw(term)?;

        // Re-plan rather than remove `paths` directly: the pinned list is what
        // bounds the sweep, and re-deciding is what keeps a worktree that got
        // dirty between the prompt and the keystroke.
        let planned: Vec<worktrees::Planned> = worktrees::plan(&self.git, &self.base)?
            .into_iter()
            .filter(|p| paths.contains(&p.worktree.path))
            .collect();
        let mut removed = 0usize;
        let mut failed = 0usize;
        for swept in worktrees::sweep(&self.git, &planned) {
            match swept.error {
                None => {
                    removed += 1;
                    self.log.push(Line::new(
                        format!("removed {}", swept.path),
                        Style::fg(GREEN),
                    ));
                }
                Some(e) => {
                    failed += 1;
                    self.log.push(Line::new(
                        format!("FAILED  {}: {e}", swept.path),
                        Style::fg(RED),
                    ));
                }
            }
        }
        let kept = paths.len().saturating_sub(removed + failed);
        if kept > 0 {
            self.log.push(Line::new(
                format!("{kept} worktree(s) changed since the plan and were kept"),
                Style::dim(),
            ));
        }
        self.log_to_end(term);
        self.note(
            format!("removed {removed} worktree(s)"),
            if failed > 0 {
                Style::fg(RED)
            } else {
                Style::fg(GREEN)
            },
        );
        Ok(())
    }

    /// Delete `short` from `targets` and record it on the pane. Every caller
    /// reaches here having already decided; this is where it happens.
    ///
    /// The typeahead drop is at no caller of this, deliberately: every path
    /// out of here that RETURNS reaches `refresh_quietly`, so `reload` sets it
    /// — and `show_list` sets it again when the list is next revealed, which is
    /// the keystroke that matters when a delete happened with the log pane up.
    /// The two `?` returns close the window, so there is nothing left to
    /// mis-aim.
    fn run_delete(
        &mut self,
        short: &str,
        targets: &[land::DeleteTarget],
        term: &mut dyn Ui,
    ) -> io::Result<()> {
        self.log_title = format!("deleting {short} from the remotes");
        self.screen = Screen::Log;
        self.log
            .push(Line::new(format!("deleting {short}…"), Style::fg(YELLOW)));
        self.log_to_end(term);
        self.redraw(term)?;

        let mut deleted = land::delete_branch(&self.git, &self.base, short, targets)?;
        let (all_ok, count) = (deleted.all_ok, deleted.count());
        self.log.extend(std::mem::take(&mut deleted.log));
        self.log.push(match (all_ok, count) {
            (true, 0) => Line::new("nothing to delete", Style::fg(YELLOW)),
            (true, n) => Line::new(
                format!(
                    "deleted {short} from {n} remote{}",
                    if n == 1 { "" } else { "s" }
                ),
                Style::fg(GREEN).with_bold(),
            ),
            (false, _) => Line::new("some deletes failed", Style::fg(RED).with_bold()),
        });
        self.log_to_end(term);
        self.refresh_quietly();
        Ok(())
    }

    /// Re-read the branch list, downgrading a failure to a status note.
    fn refresh_quietly(&mut self) {
        let Err(e) = self.reload(false) else { return };
        if e.kind() != io::ErrorKind::OutOfMemory {
            let policy = self.git.admission();
            if td_alloc::format_in(policy, format_args!("(branch list not refreshed: {e})"))
                .and_then(|text| {
                    td_alloc::push_in(policy, &mut self.log, Line::new(text, Style::fg(YELLOW)))
                        .map_err(|_| td_alloc::FormatError::Allocation)
                })
                .is_ok()
            {
                return;
            }
        }
        self.note(
            "Branch list not refreshed: allocation refused. See the operation log.",
            Style::fg(YELLOW),
        );
    }
}

/// Width of the branch-name column: the longest name, measured in the same
/// cells `clip_cols` and the row padding use, one a scalar, as the window
/// draws them.
fn name_column<'a>(names: impl Iterator<Item = &'a String>) -> usize {
    names
        .map(|n| view::sanitize(n, MAX_NAME_COL).1)
        .max()
        .unwrap_or(20)
        .clamp(12, MAX_NAME_COL)
}

/// How wide a fixed-vocabulary column has to be for these cells, `floor` being
/// its usual width — so the common table does not jitter as branches come and
/// go, and an unbounded cell still gets the room it needs.
///
/// Chars, not the display columns the branch name beside it is measured in:
/// these cells are this crate's own ASCII, where a name comes from the world. A
/// test holds every verdict to that. DELIBERATELY unclamped, where the name
/// column stops at `MAX_NAME_COL`: a name clipped with an ellipsis is still
/// that name, while `10/100!` clipped to six is `10/100`, a verdict that reads
/// as agreement. One outlier branch therefore costs every row some SUBJECT,
/// which the frame's own clip bounds — a row is sanitized to the window's
/// width like any other, so nothing but that subject is lost.
fn fitted<'a>(cells: impl Iterator<Item = &'a str>, floor: usize) -> usize {
    cells
        .map(|c| c.chars().count())
        .chain([floor])
        .max()
        .unwrap_or(floor)
}

/// Whether every commit a landing would replay carries the record AGENTS.md
/// requires — the other half of the READY cell, shared with `--list` for the
/// reason [`git::Git::prospect_of`] is: two scans of the same commits are two
/// answers that can differ.
///
/// One log per branch. A branch whose commits cannot be read stays `Unknown`
/// rather than `Ready`: the column may never invent a record.
pub fn readiness_of(
    git: &Git,
    base_oid: Option<&str>,
    tip: &str,
    counts: Option<(u32, u32)>,
) -> io::Result<record::Readiness> {
    let Some(base_oid) = base_oid else {
        return Ok(record::Readiness::Unknown);
    };
    let range = td_alloc::format_in(git.admission(), format_args!("{base_oid}..{tip}"))
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    match git.commit_records(&range) {
        // Cross-checked against the count for-each-ref reported, which is free
        // and comes from a different query: a batch that lost a commit to a
        // separator in someone's message must not read as ready. Without counts
        // (pre-2.41 git) there is nothing to compare, and the scan stands on
        // its own parse.
        Ok(commits) => Ok(match counts {
            Some((ahead, _)) => record::readiness_for(ahead as usize, &commits),
            None => record::readiness(&commits),
        }),
        Err(e) if e.kind() == io::ErrorKind::OutOfMemory => Err(e),
        Err(_) => Ok(record::Readiness::Unknown),
    }
}

/// What one target's proof came to. `Refused` carries the reason rather than a
/// bare no, because the pane it lands on is the only record an unconfirmed
/// delete leaves — and the four refusals are four different things to be told.
enum Proof {
    /// The base oid the branch was proved against, as the remote holds it.
    Carried(String),
    Refused(&'static str),
}

/// A row's A/B cell. The behind half is ancestry and stays so; the AHEAD half
/// says how many commits a LANDING would take, which on a row that reads
/// `landed` is none.
///
/// `%(ahead-behind:)` counts by ancestry alone, and a landing REWRITES the oids
/// it replays, so the branch's own copies survive on the remote and go on being
/// counted: the reported row was `10/34 landed` — a cell answering "ten commits
/// waiting" beside one answering "nothing here", about the same branch. The
/// number was never wrong about ancestry, but nothing on this screen is about
/// ancestry: every other column answers what a landing would do, and the READY
/// cell had already been taught to.
///
/// Only the count a query PROVED is zero is replaced. A partially landed branch
/// — some commits upstream by patch, some not — still shows its ancestry count
/// and so overstates what `r` would replay (`r` says which it skipped when it
/// runs). Closing that needs the patch count on every branch rather than on the
/// few whose merge conflicts, which is a per-branch process this deliberately
/// does not spend.
pub fn counts_cell(b: &Branch, prospect: git::Prospect) -> String {
    match (takes_nothing(b, prospect), b.counts) {
        (true, Some((_, behind))) => format!("0/{behind}"),
        // No counts at all (pre-2.41 git): the landing's half is still known.
        (true, None) => "0/?".to_string(),
        _ => b.counts_label(),
    }
}

/// Whether the ahead half of that cell is KNOWN to be zero — a branch carrying
/// nothing the base does not already have, either because a query proved it or
/// because ancestry counts none. Not knowing counts as ahead: `?/?` is a branch
/// this cannot vouch for.
///
/// This is the CELL's rule and nothing else's. `D`'s skipped confirmation asks
/// a stricter question of its own — see `offer_delete`.
fn takes_nothing(b: &Branch, prospect: git::Prospect) -> bool {
    matches!(prospect, git::Prospect::Nothing) || b.nothing_ahead()
}

/// A row's READY cell and whether it is de-emphasised — pure, so the rule is
/// testable without a window or a repo, as `worktrees::decide` is.
///
/// `landed` outranks the record because the column answers "is there anything
/// here for me", and a record is only an answer while something is left to
/// land. A branch the base already carries shows `ok` on ancestry alone, which
/// reads as commits waiting — for a landing that would refuse them with
/// "nothing to replay". Both spellings of contributing nothing dim, so `landed`
/// is the WORD for a state the list already had a colour for.
///
/// `-` outranks `landed` in turn: a branch with no commits over the base never
/// landed anything, and it is asked the question at all only where git reports
/// no ahead-behind counts (pre-2.41), where the merge of an ancestor branch
/// answers yes.
///
/// `!merge` is the same failure as `landed` one step further out: a branch that
/// does not merge onto the base cannot be landed by either key — a squash stops
/// at the conflict, a replay refuses for want of a reviewed tree — and `ok` is
/// again the cell that reads as an invitation. It replaces the record's label
/// only where that label is `ok`, because one cell holds one reason and every
/// other label already says "not ready": a branch owing records owes them
/// whether or not it merges, and how MANY is a thing no conflict can report.
/// It does not dim — unlike `landed` and `-`, there IS something here.
///
/// `landed` outranks `!merge` where a branch is BOTH, which is the reported row
/// itself: it does not merge, and it has nothing left to land. Worth stating,
/// because the cell that wins is the less alarming one and it is not the whole
/// truth — `s` on such a row still stops in a conflicted work tree. It is the
/// right call anyway: the column answers "is there anything here for me", the
/// answer is no, and a dimmed row says so where `!merge` would send its agent
/// to rebase work that is already upstream. `landed` therefore means "the base
/// carries this branch's WORK", not "the base carries its tree".
pub fn ready_cell(
    b: &Branch,
    readiness: Option<&record::Readiness>,
    prospect: git::Prospect,
) -> (String, bool) {
    let label = readiness.map_or_else(|| "?".to_string(), record::Readiness::label);
    if matches!(readiness, Some(record::Readiness::Empty)) {
        return (label, true);
    }
    match prospect {
        git::Prospect::Nothing => ("landed".to_string(), true),
        git::Prospect::Conflicted if matches!(readiness, Some(record::Readiness::Ready)) => {
            ("!merge".to_string(), false)
        }
        git::Prospect::Conflicted | git::Prospect::Outstanding => (label, b.nothing_ahead()),
    }
}

/// Clip to `max` cells with an ellipsis, returning the text and the cells it
/// occupies: one a scalar, as `view::sanitize` measures and the window draws.
fn clip_cols(text: &str, max: usize) -> (String, usize) {
    // One column of headroom tells truncation apart from an exact fit.
    let (probe, w) = view::sanitize(text, max.saturating_add(1));
    if w <= max {
        return (probe, w);
    }
    let (mut out, mut w) = view::sanitize(text, max.saturating_sub(1));
    if max > 0 {
        out.push('\u{2026}');
        w += 1;
    }
    (out, w)
}

/// Keep `sel` inside a window `height` tall that starts at `top`.
fn scroll_top(sel: usize, top: usize, height: usize) -> usize {
    if height == 0 {
        return 0;
    }
    if sel < top {
        sel
    } else if sel >= top + height {
        sel + 1 - height
    } else {
        top
    }
}

fn step(current: usize, by: usize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    (current + by).min(len - 1)
}

/// Keys that move a pane rather than answer the confirmation drawn over it.
/// Enter is deliberately absent: over a prompt it reads as an answer, and the
/// safe reading of an ambiguous answer is "no".
fn is_scroll(key: Key) -> bool {
    matches!(
        key,
        Key::Char('j')
            | Key::Char('k')
            | Key::Char(' ')
            | Key::Char('b')
            | Key::Char('g')
            | Key::Char('G')
            | Key::Up
            | Key::Down
            | Key::PageUp
            | Key::PageDown
            | Key::Home
            | Key::End
            | Key::Ctrl('f')
            | Key::Ctrl('b')
            | Key::Ctrl('d')
            | Key::Ctrl('u')
    )
}

/// Scroll a `total`-line buffer shown `rows - 2` lines at a time.
fn scroll_by(scroll: usize, key: Key, total: usize, rows: usize) -> usize {
    let height = rows.saturating_sub(2).max(1);
    let max = total.saturating_sub(height);
    let next = match key {
        Key::Char('j') | Key::Down | Key::Enter => scroll + 1,
        Key::Char('k') | Key::Up => scroll.saturating_sub(1),
        Key::Char(' ') | Key::PageDown | Key::Ctrl('f') => scroll + height,
        Key::Char('b') | Key::PageUp | Key::Ctrl('b') => scroll.saturating_sub(height),
        Key::Ctrl('d') => scroll + height / 2,
        Key::Ctrl('u') => scroll.saturating_sub(height / 2),
        Key::Char('g') | Key::Home => 0,
        Key::Char('G') | Key::End => max,
        _ => scroll,
    };
    next.min(max)
}

fn heading(text: &str) -> Line {
    Line::new(text, Style::fg(CYAN).with_bold())
}

/// Colour a diff line by its leading marker. `+++`/`---` are file headers and
/// must be matched before the single-character add/remove markers.
pub fn diff_style(line: &str) -> Style {
    const FILE_HEADERS: &[&str] = &[
        "diff --git",
        "index ",
        "new file",
        "deleted file",
        "old mode",
        "new mode",
        "rename ",
    ];
    if FILE_HEADERS.iter().any(|p| line.starts_with(p))
        || line.starts_with("+++")
        || line.starts_with("---")
    {
        Style::bold()
    } else if line.starts_with("@@") {
        Style::fg(CYAN)
    } else if line.starts_with('+') {
        Style::fg(GREEN)
    } else if line.starts_with('-') {
        Style::fg(RED)
    } else {
        Style::PLAIN
    }
}

/// Assemble the scrollable review buffer: the commits a landing takes, the
/// message a squash would commit them with, then the diff itself.
fn preview_lines(branch: &Branch, p: &Preview, base: &str, now: i64) -> Vec<Line> {
    let mut out = Vec::new();
    out.push(heading("branch"));
    out.push(Line::plain(format!("  {}", branch.refname)));
    out.push(Line::plain(match branch.counts {
        Some((a, b)) => format!(
            "  {} · {} ago · {a} ahead / {b} behind {base}",
            branch.author,
            branch.age(now)
        ),
        None => format!("  {} · {} ago", branch.author, branch.age(now)),
    }));
    out.push(Line::new(
        format!(
            "  tip {}  merge-base {}",
            land::short(&branch.commit),
            land::short(&p.merge_base)
        ),
        Style::dim(),
    ));
    out.push(Line::blank());

    out.push(heading(&format!(
        "commits ({}) — review record: {}",
        p.commits.len(),
        record::readiness_for(p.commits.len(), &p.records).label()
    )));
    if p.commits.is_empty() {
        out.push(Line::new("  (none)", Style::fg(RED)));
    }
    for (i, c) in p.commits.iter().enumerate() {
        out.push(Line::plain(format!("  {c}")));
        // Annotate from the record read for THIS commit: `--oneline` abbreviates
        // the oid, so pair them by that prefix rather than trusting position.
        let abbrev = c.split_whitespace().next().unwrap_or_default();
        let rec = p
            .records
            .get(i)
            .filter(|r| !abbrev.is_empty() && r.oid.starts_with(abbrev));
        if let Some(r) = rec {
            for problem in record::commit_problems(r) {
                out.push(Line::new(format!("      ! {problem}"), Style::fg(YELLOW)));
            }
        }
    }
    out.push(Line::blank());

    out.push(heading("squash commit message (s)"));
    if p.message.trim().is_empty() {
        out.push(Line::new("  (empty)", Style::fg(RED)));
    }
    // Not de-emphasised: this is the message a squash landing commits with, the
    // one thing in the pane that must be read word for word. A replay (r)
    // carries each commit's own message instead, listed above.
    for l in p.message.lines() {
        out.push(Line::plain(format!("  {l}")));
    }
    out.push(Line::blank());

    if let Some(note) = &p.note {
        out.push(Line::new(format!("  ! {note}"), Style::fg(RED).with_bold()));
        out.push(Line::blank());
    }

    out.push(heading("diffstat"));
    if p.stat.trim().is_empty() {
        out.push(Line::new("  (no changes vs the base)", Style::fg(RED)));
    }
    for l in p.stat.lines() {
        out.push(Line::plain(format!("  {l}")));
    }
    out.push(Line::blank());

    out.push(heading("diff"));
    for l in p.diff.lines() {
        out.push(Line::new(l.to_string(), diff_style(l)));
    }
    out
}

/// An app reviewing one branch of a repository that is not there, for a test
/// that drives the state machine without git.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) fn reviewing_fixture() -> App {
    let mut app = App::new(
        Git::new(std::path::PathBuf::from("/nonexistent")).unwrap(),
        "main".to_string(),
    );
    app.reviewing = Some(Reviewing {
        refname: "origin/b00".to_string(),
        oid: "1".repeat(40),
        base_oid: "2".repeat(40),
        document: Arc::new(Document::new(1, &[Line::plain("diff")])),
        files: files::Files::default(),
        empty: false,
    });
    app.screen = Screen::Review;
    app
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// A `Ui` that records frames' text instead of showing them. The state
    /// machine is only reachable from a test through this: the window needs a
    /// compositor.
    struct FakeUi {
        frames: Vec<String>,
        drains: usize,
        drain_fails: bool,
    }

    impl FakeUi {
        fn new() -> FakeUi {
            FakeUi {
                frames: Vec::new(),
                drains: 0,
                drain_fails: false,
            }
        }

        fn last(&self) -> &str {
            self.frames.last().map_or("", String::as_str)
        }
    }

    impl Ui for FakeUi {
        fn size(&self) -> (usize, usize) {
            (24, 80)
        }

        fn draw(&mut self, frame: Frame) -> io::Result<()> {
            self.frames.push(frame.text());
            Ok(())
        }

        fn drain_input(&mut self) -> io::Result<()> {
            self.drains += 1;
            if self.drain_fails {
                return Err(io::Error::other("drain failed"));
            }
            Ok(())
        }
    }

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// A complete review record, for the tests that need a commit whose READY
    /// cell reads `ok` — the rest leave it owing reviews, which most of them do
    /// not care about.
    const RECORD: &str = "Reviewed-by: subagent/gpt-6.2-astra\nReview-effort: high\nChecks: green";

    /// A work tree on `main` with one branch published to `origin`, present
    /// locally only as a remote-tracking ref.
    fn repo(tag: &str) -> (td_fs::TempDir, PathBuf) {
        let root = td_fs::TempDir::new(&format!("td-review-app-{tag}")).unwrap();
        let origin = root.join("origin.git");
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        git_in(
            &root,
            &["init", "--bare", "-b", "main", &origin.to_string_lossy()],
        );
        git_in(&root, &["init", "-b", "main", &work.to_string_lossy()]);
        git_in(&work, &["config", "user.name", "Integrator"]);
        git_in(
            &work,
            &["config", "user.email", "integrator@example.invalid"],
        );
        std::fs::write(work.join("f"), "one\n").unwrap();
        git_in(&work, &["add", "f"]);
        git_in(&work, &["commit", "-m", "base"]);
        git_in(
            &work,
            &["remote", "add", "origin", &origin.to_string_lossy()],
        );
        git_in(&work, &["push", "origin", "main"]);
        git_in(&work, &["checkout", "-b", "work-0001-feature"]);
        std::fs::write(work.join("f"), "two\n").unwrap();
        git_in(&work, &["commit", "-am", "feature: step"]);
        git_in(&work, &["push", "origin", "work-0001-feature"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0001-feature"]);
        (root, work)
    }

    fn app_on(work: &Path) -> App {
        let git = Git::discover(work).unwrap();
        let mut app = App::new(git, "main".to_string());
        app.reload(false).unwrap();
        complete_checks(&mut app);
        app
    }

    #[test]
    fn branch_check_inputs_and_worker_results_spend_one_session_allowance() {
        (|| {
            for n in 0..32 {
                let mut app = listed_app(1);
                app.readiness.clear();
                app.base_oid = Some("2".repeat(40));
                let budget = td_alloc::Budget::with_reservation_limit(usize::MAX, n).unwrap();
                app.git = Git::with_admission(PathBuf::from("/missing"), budget);
                let revision = AtomicU64::new(app.checks_revision());
                let result = (|| {
                    let worker = app.git.try_clone()?;
                    assert!(worker.admission().ptr_eq(app.git.admission()));
                    let job = app.pending_checks()?.unwrap();
                    std::thread::scope(|scope| {
                        scope.spawn(|| job.run(&worker, &revision)).join().unwrap()
                    })
                })();
                match result {
                    Err(error) => {
                        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
                        assert!(app.readiness.is_empty());
                        assert!(app.render(12, 100).text().contains('…'));
                    }
                    Ok(Some(checked)) => {
                        assert!(n > 1);
                        assert!(app.finish_checks(checked));
                        assert_eq!(app.readiness, [record::Readiness::Unknown]);
                        return;
                    }
                    Ok(None) => panic!("the current revision was discarded"),
                }
            }
            panic!("branch checks never admitted");
        })();
    }

    #[test]
    fn exhausted_refresh_retains_the_operation_log() {
        let mut app = listed_app(1);
        app.git = Git::with_admission(
            PathBuf::from("/missing"),
            td_alloc::Budget::with_reservation_limit(usize::MAX, 0).unwrap(),
        );
        app.log.push(Line::plain("operation result"));
        app.refresh_quietly();
        assert!(matches!(app.status, Cow::Borrowed(text) if text.contains("allocation refused")));
        assert_eq!(app.log.len(), 1);
        assert_eq!(app.log[0].text, "operation result");
        assert_eq!(
            app.open_review().unwrap_err().kind(),
            io::ErrorKind::OutOfMemory
        );
    }

    #[test]
    #[ignore = "drives a real git repo; the host preflight supplies git"]
    fn preview_of_a_non_utf8_commit_uses_only_session_storage() {
        let (_root, work) = repo("preview-admission");
        let tree = git_in(&work, &["rev-parse", "origin/work-0001-feature^{tree}"]);
        let parent = git_in(&work, &["rev-parse", "main"]);
        let mut object = format!("tree {}\nparent {}\nauthor T <t@example.invalid> 1700000000 +0000\ncommitter T <t@example.invalid> 1700000000 +0000\n\n", tree.trim(), parent.trim()).into_bytes();
        object.extend_from_slice(b"legacy \xff\n");
        std::fs::write(work.join("raw-object"), object).unwrap();
        let oid = git_in(&work, &["hash-object", "-t", "commit", "-w", "raw-object"]);
        assert_eq!(oid.trim().len(), 40);
        git_in(
            &work,
            &[
                "update-ref",
                "refs/remotes/origin/work-0001-feature",
                oid.trim(),
            ],
        );
        let mut app = app_on(&work);
        (|| {
            for attempts in 0..64 {
                app.git = Git::with_admission(
                    work.clone(),
                    td_alloc::Budget::with_reservation_limit(usize::MAX, attempts).unwrap(),
                );
                match app.open_review() {
                    Ok(()) => {
                        assert!(attempts > 2);
                        assert!(app.reviewing.is_some());
                        assert!(app.render(120, 160).text().contains("not UTF-8"));
                        return;
                    }
                    Err(error) => {
                        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
                        assert!(app.reviewing.is_none());
                    }
                }
            }
            panic!("preview never admitted");
        })();
    }

    fn complete_checks(app: &mut App) {
        if let Some(job) = app.pending_checks().unwrap() {
            let current = AtomicU64::new(app.checks_revision());
            app.finish_checks(job.run(app.git(), &current).unwrap().unwrap());
        }
    }

    #[test]
    #[ignore = "drives a real git repo; the host preflight supplies git"]
    fn cleanup_confirmation_holds_to_the_previewed_tip() {
        let (root, work) = repo("cleanup");
        let remote = root.join("origin.git");
        git_in(&work, &["checkout", "-b", "old"]);
        let commit = Command::new("git")
            .current_dir(&work)
            .env("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["commit", "--allow-empty", "-m", "old tip"])
            .output()
            .unwrap();
        assert!(commit.status.success());
        git_in(&work, &["push", "origin", "old"]);
        git_in(&work, &["checkout", "main"]);
        let old = git_in(&remote, &["rev-parse", "refs/heads/old"]);
        let mut app = app_on(&work);
        let mut admitted = false;
        for attempts in 0..128 {
            let budget = td_alloc::Budget::with_reservation_limit(usize::MAX, attempts).unwrap();
            let mut trial = App::new(
                Git::with_admission(work.to_path_buf(), budget),
                "main".into(),
            );
            let result = trial.handle(Key::Char('C'), &mut FakeUi::new());
            assert_eq!(git_in(&remote, &["rev-parse", "refs/heads/old"]), old);
            match result {
                Err(error) => {
                    assert!(trial.prompt.is_none());
                    assert_eq!(error.kind(), std::io::ErrorKind::OutOfMemory);
                }
                Ok(_) => {
                    assert!(attempts > 0);
                    assert!(
                        matches!(trial.prompt, Some(Prompt::Cleanup(ref candidates)) if candidates.iter().any(|c| c.short == "old"))
                    );
                    admitted = true;
                    break;
                }
            }
        }
        assert!(admitted);
        // Refusing storage for the completed logs must precede every deletion.
        let budget = td_alloc::Budget::with_reservation_limit(usize::MAX, 0).unwrap();
        let mut denied = App::new(
            Git::with_admission(work.to_path_buf(), budget),
            "main".into(),
        );
        let item = cleanup::Candidate {
            short: "old".into(),
            target: land::DeleteTarget {
                remote: "origin".into(),
                oid: old.clone(),
            },
        };
        let mut ui = FakeUi::new();
        assert_eq!(
            denied.run_cleanup(&[item], &mut ui).unwrap_err().kind(),
            io::ErrorKind::OutOfMemory
        );
        assert_eq!(git_in(&remote, &["rev-parse", "refs/heads/old"]), old);

        app.handle(Key::Char('C'), &mut ui).unwrap();
        app.redraw(&mut ui).unwrap();
        assert!(ui.last().contains("origin/old"));
        assert!(matches!(app.prompt, Some(Prompt::Cleanup(_))));
        app.handle(Key::Char('n'), &mut ui).unwrap();
        assert_eq!(git_in(&remote, &["rev-parse", "refs/heads/old"]), old);

        app.handle(Key::Char('q'), &mut ui).unwrap();
        app.handle(Key::Char('C'), &mut ui).unwrap();
        assert!(matches!(app.prompt, Some(Prompt::Cleanup(_))));
        git_in(&remote, &["branch", "-f", "old", "main"]);
        git_in(&work, &["fetch", "origin"]);
        app.handle(Key::Char('y'), &mut ui).unwrap();
        assert!(app.status.contains("failed"), "{}", app.status);
        let rendered = app.render(50, 160).text();
        assert!(rendered.contains("origin/old"), "{rendered}");
        assert!(app.cleanup_logs.len() >= 2);
        assert!(app.cleanup_logs.last().is_some_and(|log| !log.is_empty()));
        app.handle(Key::Char('q'), &mut ui).unwrap();
        assert!(app.cleanup_logs.is_empty());
        assert_eq!(
            git_in(&remote, &["rev-parse", "old"]),
            git_in(&remote, &["rev-parse", "main"])
        );
    }

    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn fetch_reuses_unchanged_branch_checks_and_defers_changed_checks() {
        let (root, work) = repo("fetch-checks");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();
        let original = app.checks_revision();

        app.handle(Key::Char('f'), &mut ui).unwrap();
        assert_eq!(app.checks_revision(), original);
        assert!(app.pending_checks().unwrap().is_none());

        git_in(
            &root.join("origin.git"),
            &["branch", "--force", "work-0001-feature", "main"],
        );
        app.handle(Key::Char('f'), &mut ui).unwrap();

        assert_eq!(app.status, "fetched origin");
        assert_ne!(app.checks_revision(), original);
        assert!(app.pending_checks().unwrap().is_some());
        assert!(app
            .render(10, 100)
            .lines()
            .iter()
            .any(|line| line.text.contains("origin/work-0001-feature") && line.text.contains('…')));
        complete_checks(&mut app);
        assert_eq!(app.readiness, [record::Readiness::Empty]);
    }

    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn old_checks_cannot_set_verdicts_for_a_new_base() {
        let (root, work) = repo("old-checks");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();
        app.reload(true).unwrap();
        let current = AtomicU64::new(app.checks_revision());
        let stale = app.pending_checks().unwrap().unwrap();
        let old_result = app
            .pending_checks()
            .unwrap()
            .unwrap()
            .run(app.git(), &current)
            .unwrap()
            .unwrap();

        git_in(&work, &["merge", "--ff-only", "origin/work-0001-feature"]);
        app.reload(false).unwrap();
        current.store(app.checks_revision(), Ordering::Relaxed);
        assert!(stale.run(app.git(), &current).unwrap().is_none());
        app.finish_checks(old_result);
        assert!(app.pending_checks().unwrap().is_some());

        app.handle(Key::Char('D'), &mut ui).unwrap();
        assert!(matches!(app.prompt, Some(Prompt::Delete { .. })));
        assert!(git_in(&root.join("origin.git"), &["show-ref"]).contains("work-0001-feature"));
    }

    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn completing_branch_checks_preserves_filter_input() {
        let (_root, work) = repo("filter-during-checks");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();
        app.reload(true).unwrap();
        app.settle_prompt(&mut ui).unwrap();
        app.handle(Key::Char('/'), &mut ui).unwrap();
        app.handle(Key::Char('a'), &mut ui).unwrap();

        complete_checks(&mut app);
        assert!(!app.stale_typeahead());
        assert!(!app.is_delete_shortcut(Key::Char('D')));
        app.handle(Key::Char('D'), &mut ui).unwrap();
        app.handle(Key::Enter, &mut ui).unwrap();

        assert_eq!(app.filter, "aD");
        assert!(app.is_delete_shortcut(Key::Char('D')));
    }

    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn branch_records_can_be_read_without_the_base_tree() {
        let (_root, work) = repo("missing-base-tree");
        git_in(&work, &["merge", "--ff-only", "origin/work-0001-feature"]);
        std::fs::write(
            work.join("f"),
            "main
",
        )
        .unwrap();
        git_in(&work, &["commit", "-am", "advance the base"]);
        let tree = git_in(&work, &["rev-parse", "main^{tree}"]);
        let (dir, file) = tree.trim().split_at(2);
        std::fs::remove_file(work.join(".git/objects").join(dir).join(file)).unwrap();

        let app = app_on(&work);
        assert!(app.git.base_tree(app.base_oid.as_deref().unwrap()).is_err());
        assert_eq!(app.readiness, [record::Readiness::Empty]);
    }

    /// `discard` runs right after a destructive reset, so a check it could not
    /// run must be reported as unverified rather than as a clean tree.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_discard_that_cannot_verify_the_tree_does_not_claim_it_is_clean() {
        let (root, work) = repo("discard-blind");
        // Breaks `git status` and nothing else — `reset --hard` still works.
        git_in(&work, &["config", "status.showUntrackedFiles", "bogus"]);
        let git = Git::discover(&work).unwrap();
        let log = land::discard(&git).unwrap();
        let text = log
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("could not be checked"), "{text}");
        assert!(!text.contains("back at HEAD"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The delete confirmation must be raised on the pane that carries the
    /// target list: the one-row prompt bar clips, so confirming from the list
    /// screen would mean confirming an irreversible remote delete having seen
    /// neither the remotes nor the full branch name.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn pressing_d_shows_what_will_be_deleted_on_the_visible_pane() {
        let (root, work) = repo("d-shows");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        app.handle(Key::Char('D'), &mut ui).unwrap();
        app.redraw(&mut ui).unwrap();

        let frame = ui.last();
        assert!(
            frame.contains("will delete"),
            "the pane must say what is at stake:\n{frame}"
        );
        assert!(
            frame.contains("work-0001-feature"),
            "the branch must be named:\n{frame}"
        );
        assert!(
            frame.contains("origin"),
            "the remote must be named:\n{frame}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// `s` is the only key that still raises a bar, so the bar must name what
    /// it is confirming — and the key both landings replaced must no longer
    /// land anything at all.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn the_bar_names_the_squash_it_confirms() {
        let (root, work) = repo("land-bar");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        app.handle(Key::Enter, &mut ui).unwrap();
        app.handle(Key::Char('s'), &mut ui).unwrap();
        app.redraw(&mut ui).unwrap();
        let frame = ui.last().to_string();
        assert!(
            frame.contains("squash into one commit"),
            "s must say so:\n{frame}"
        );

        app.handle(Key::Char('n'), &mut ui).unwrap();
        app.handle(Key::Char('a'), &mut ui).unwrap();
        assert!(
            app.prompt.is_none(),
            "the retired approve key must not raise a landing"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// `r` lands on the keystroke, as `p` does: no bar to answer, and nothing
    /// left pending for a later keystroke to answer by accident.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn r_lands_without_asking_and_s_still_asks() {
        let (root, work) = repo("r-no-confirm");
        let before = git_in(&work, &["rev-parse", "main"]).trim().to_string();
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        app.handle(Key::Enter, &mut ui).unwrap();
        app.handle(Key::Char('r'), &mut ui).unwrap();
        assert!(app.prompt.is_none(), "r must not raise a confirmation");
        assert!(
            app.stale_typeahead(),
            "the keys typed before the land must be dropped"
        );
        assert_ne!(
            git_in(&work, &["rev-parse", "main"]).trim(),
            before,
            "r must land on the keystroke"
        );

        // The other key is unchanged: it still asks, and cancelling still cancels.
        let (root2, work2) = repo("s-still-asks");
        let before2 = git_in(&work2, &["rev-parse", "main"]).trim().to_string();
        let mut app = app_on(&work2);
        app.handle(Key::Enter, &mut ui).unwrap();
        app.handle(Key::Char('s'), &mut ui).unwrap();
        assert!(app.prompt.is_some(), "s must still confirm");
        app.handle(Key::Char('n'), &mut ui).unwrap();
        assert_eq!(
            git_in(&work2, &["rev-parse", "main"]).trim(),
            before2,
            "cancel must cancel"
        );
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(root2);
    }

    /// What the confirmation used to cover for free. `r` swaps the review pane
    /// for the log, where `q` goes to the branch list and `p` THERE publishes
    /// and sweeps without asking — so one read of `r q p` would publish work
    /// nobody confirmed, with the last two keys typed against a pane that was
    /// still on screen when they were pressed.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn keys_typed_behind_an_unconfirmed_land_do_not_reach_the_push() {
        let (root, work) = repo("r-typeahead");
        let origin = root.join("origin.git");
        let published = git_in(&origin, &["rev-parse", "main"]).trim().to_string();
        let before = git_in(&work, &["rev-parse", "main"]).trim().to_string();
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        app.handle(Key::Enter, &mut ui).unwrap();
        app.feed(
            vec![Key::Char('r'), Key::Char('q'), Key::Char('p')],
            &mut ui,
        )
        .unwrap();

        assert_ne!(
            git_in(&work, &["rev-parse", "main"]).trim(),
            before,
            "r must still land"
        );
        assert_eq!(
            git_in(&origin, &["rev-parse", "main"]).trim(),
            published,
            "the keys behind r reached the push"
        );
        assert!(
            app.stale_typeahead(),
            "the rest of that read must be dropped"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// An empty pane has nothing for either key, and `r` must not land on one
    /// just because it no longer stops to ask.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn r_still_refuses_a_branch_with_nothing_to_land() {
        let (root, work) = repo("r-empty");
        // Land it once, so the branch changes nothing on top of the base.
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();
        for key in [Key::Enter, Key::Char('r')] {
            app.handle(key, &mut ui).unwrap();
        }
        let landed = git_in(&work, &["rev-parse", "main"]).trim().to_string();

        let mut app = app_on(&work);
        app.handle(Key::Enter, &mut ui).unwrap();
        app.handle(Key::Char('r'), &mut ui).unwrap();
        assert_eq!(
            git_in(&work, &["rev-parse", "main"]).trim(),
            landed,
            "an empty pane must not land again"
        );
        app.redraw(&mut ui).unwrap();
        assert!(
            ui.last().contains("nothing to land"),
            "and must say why:\n{}",
            ui.last()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// `r` replays the branch's own commits: one sitting on the base tip is a
    /// fast-forward, so what lands is that very commit. `s` builds a new one.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn r_lands_the_branchs_own_commit_where_s_builds_a_new_one() {
        // `s` is answered, `r` is not: it lands on the keystroke.
        for (tag, keys, same) in [
            ("land-r", vec![Key::Enter, Key::Char('r')], true),
            (
                "land-s",
                vec![Key::Enter, Key::Char('s'), Key::Char('y')],
                false,
            ),
        ] {
            let (root, work) = repo(tag);
            // Squashing two commits changes the parent even if both identities
            // and timestamps happen to match the original authorship.
            git_in(&work, &["checkout", "--detach", "origin/work-0001-feature"]);
            std::fs::write(work.join("f"), "three\n").unwrap();
            git_in(&work, &["commit", "-am", "feature: another step"]);
            git_in(
                &work,
                &["push", "origin", "HEAD:refs/heads/work-0001-feature"],
            );
            git_in(&work, &["checkout", "main"]);
            let tip = git_in(
                &work,
                &["rev-parse", "refs/remotes/origin/work-0001-feature"],
            )
            .trim()
            .to_string();
            let before = git_in(&work, &["rev-parse", "main"]).trim().to_string();
            let mut app = app_on(&work);
            let mut ui = FakeUi::new();

            for key in keys {
                app.handle(key, &mut ui).unwrap();
            }

            let landed = git_in(&work, &["rev-parse", "main"]).trim().to_string();
            assert_ne!(landed, before, "nothing landed");
            if same {
                assert_eq!(landed, tip, "r must land the branch's own commit");
            } else {
                assert_ne!(landed, tip, "s must build a commit of its own");
                assert_eq!(
                    git_in(&work, &["rev-list", "--count", "main"]).trim(),
                    "2",
                    "s must land exactly one commit on the base"
                );
            }
            let _ = std::fs::remove_dir_all(root);
        }
    }

    /// Landing commits and stops. Publishing is `p`, a separate deliberate
    /// step — so `s y` must leave every remote exactly where it was, and must
    /// not delete a branch whose work is still only local.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn landing_commits_but_publishes_nothing_until_p() {
        let (root, work) = repo("land-no-push");
        let origin = root.join("origin.git");
        let before = git_in(&origin, &["rev-parse", "main"]).trim().to_string();
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        for key in [Key::Enter, Key::Char('s'), Key::Char('y')] {
            app.handle(key, &mut ui).unwrap();
        }

        assert!(
            app.prompt.is_none(),
            "landing must not raise a confirmation of its own"
        );
        assert_eq!(
            git_in(&origin, &["rev-parse", "main"]).trim(),
            before,
            "landing published"
        );
        assert!(
            git_in(&origin, &["rev-parse", "--verify", "work-0001-feature"])
                .trim()
                .len()
                >= 40,
            "the branch was deleted before its work was published"
        );
        let landed = git_in(&work, &["rev-parse", "main"]).trim().to_string();
        assert_ne!(landed, before, "landing did not commit");

        for key in [Key::Char('q'), Key::Char('p')] {
            app.handle(key, &mut ui).unwrap();
        }

        assert_eq!(
            git_in(&origin, &["rev-parse", "main"]).trim(),
            landed,
            "p did not publish"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// `p` is the decision: it publishes on the keystroke, with no confirmation
    /// to answer, and the branch whose landing it published goes with it.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn p_publishes_and_sweeps_without_asking() {
        let (root, work) = repo("push-unasked");
        let origin = root.join("origin.git");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        for key in [Key::Enter, Key::Char('s'), Key::Char('y'), Key::Char('q')] {
            app.handle(key, &mut ui).unwrap();
        }
        let landed = git_in(&work, &["rev-parse", "main"]).trim().to_string();

        app.handle(Key::Char('p'), &mut ui).unwrap();

        assert!(app.prompt.is_none(), "p must not raise a confirmation");
        assert_eq!(
            git_in(&origin, &["rev-parse", "main"]).trim(),
            landed,
            "p did not publish"
        );
        let heads = git_in(
            &origin,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        );
        assert!(
            !heads.contains("work-0001-feature"),
            "the landed branch survived: {heads}"
        );
        // Nothing left waiting: origin was the only remote and it is done.
        assert!(app.landed.is_empty(), "the swept landing is still queued");
        let _ = std::fs::remove_dir_all(root);
    }

    /// `p` reaches the base's remote alone; the mirror waits for `P`. A mirror
    /// that is slower or down must not hold up publishing the landing.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn p_pushes_the_base_remote_only_and_capital_p_reaches_the_mirror() {
        let (root, work) = repo("push-targets");
        let origin = root.join("origin.git");
        let backup = root.join("backup.git");
        git_in(
            &root,
            &["init", "--bare", "-b", "main", &backup.to_string_lossy()],
        );
        git_in(
            &work,
            &["remote", "add", "backup", &backup.to_string_lossy()],
        );
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        for key in [Key::Enter, Key::Char('s'), Key::Char('y'), Key::Char('q')] {
            app.handle(key, &mut ui).unwrap();
        }
        let landed = git_in(&work, &["rev-parse", "main"]).trim().to_string();
        app.handle(Key::Char('p'), &mut ui).unwrap();

        assert_eq!(
            git_in(&origin, &["rev-parse", "main"]).trim(),
            landed,
            "p missed origin"
        );
        assert_ne!(
            git_in(&backup, &["rev-parse", "main"]).trim(),
            landed,
            "p reached the mirror"
        );

        for key in [Key::Char('q'), Key::Char('P')] {
            app.handle(key, &mut ui).unwrap();
        }

        assert_eq!(
            git_in(&backup, &["rev-parse", "main"]).trim(),
            landed,
            "P missed the mirror"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A push only clears a branch for deletion if it published THAT branch's
    /// landing. If the base was rebuilt in between, the push carries something
    /// else and the branch must survive it — then go once the landing really
    /// does go out.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_push_that_does_not_carry_the_landing_does_not_delete_its_branch() {
        let (root, work) = repo("cleanup-gate");
        let origin = root.join("origin.git");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        for key in [Key::Enter, Key::Char('s'), Key::Char('y'), Key::Char('q')] {
            app.handle(key, &mut ui).unwrap();
        }
        let landing = git_in(&work, &["rev-parse", "main"]).trim().to_string();
        // The landing is undone and the base rebuilt: what a push publishes now
        // is not the commit that took over the branch's work.
        git_in(&work, &["reset", "--hard", "HEAD~1"]);
        std::fs::write(work.join("other"), "unrelated\n").unwrap();
        git_in(&work, &["add", "other"]);
        git_in(&work, &["commit", "-m", "someone else's commit"]);

        app.handle(Key::Char('p'), &mut ui).unwrap();

        assert!(
            git_in(&origin, &["rev-parse", "--verify", "work-0001-feature"])
                .trim()
                .len()
                >= 40,
            "the branch was cleaned up though its landing never went out"
        );

        // Put the landing back and publish it: now the sweep may take it.
        git_in(&work, &["reset", "--hard", &landing]);
        git_in(&work, &["push", "--force", "origin", "main"]);
        for key in [Key::Char('q'), Key::Char('p')] {
            app.handle(key, &mut ui).unwrap();
        }

        let heads = git_in(
            &origin,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        );
        assert!(
            !heads.contains("work-0001-feature"),
            "the landing was forgotten by the push that skipped it: {heads}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Cleanup may only reach where the push did. `p` published to origin, so
    /// a mirror that does not have the commit replacing the branch must keep
    /// the branch — deleting a published ref is irreversible.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn cleanup_spares_the_branch_on_a_mirror_the_push_did_not_reach() {
        let (root, work) = repo("cleanup-reach");
        let backup = root.join("backup.git");
        git_in(
            &root,
            &["init", "--bare", "-b", "main", &backup.to_string_lossy()],
        );
        git_in(
            &work,
            &["remote", "add", "backup", &backup.to_string_lossy()],
        );
        git_in(&work, &["push", "backup", "main"]);
        git_in(
            &work,
            &[
                "push",
                "backup",
                "refs/remotes/origin/work-0001-feature:refs/heads/work-0001-feature",
            ],
        );
        git_in(&work, &["fetch", "backup"]);
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        for key in [
            Key::Enter,
            Key::Char('s'),
            Key::Char('y'),
            Key::Char('q'),
            Key::Char('p'),
        ] {
            app.handle(key, &mut ui).unwrap();
        }

        let heads = |dir: &Path| {
            git_in(
                dir,
                &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
            )
        };
        let origin_heads = heads(&root.join("origin.git"));
        let backup_heads = heads(&backup);
        assert!(
            !origin_heads.contains("work-0001-feature"),
            "origin kept it: {origin_heads}"
        );
        assert!(
            backup_heads.contains("work-0001-feature"),
            "the mirror lost it: {backup_heads}"
        );

        // The mirror still carries it, so the landing is not done with: the
        // push that does reach the mirror takes the rest.
        for key in [Key::Char('q'), Key::Char('P')] {
            app.handle(key, &mut ui).unwrap();
        }

        assert!(
            !heads(&backup).contains("work-0001-feature"),
            "the mirror kept it: {}",
            heads(&backup)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The plan a confirmation is about can be longer than the screen, so the
    /// keys that read it must not count as answering it. `D` is the one prompt
    /// left with a plan behind it.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn scrolling_the_plan_does_not_answer_the_confirmation() {
        let (root, work) = repo("scroll-prompt");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        app.handle(Key::Char('D'), &mut ui).unwrap();
        for key in [
            Key::Char('j'),
            Key::Char('k'),
            Key::PageDown,
            Key::Char('g'),
        ] {
            app.handle(key, &mut ui).unwrap();
            assert!(
                matches!(app.prompt, Some(Prompt::Delete { .. })),
                "{key:?} answered it"
            );
        }
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert!(
            refs.contains("work-0001-feature"),
            "a scroll key deleted the branch: {refs}"
        );

        // And a real answer still lands: the pane is readable, not inert.
        app.handle(Key::Char('n'), &mut ui).unwrap();
        assert!(app.prompt.is_none(), "n did not answer the delete");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A delete the remote rejects leaves the branch in place, and the sweep
    /// must neither loop on it nor forget it: the next push tries again.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_delete_the_remote_rejects_leaves_the_branch_for_the_next_push() {
        let (root, work) = repo("delete-rejected");
        let origin = root.join("origin.git");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        for key in [Key::Enter, Key::Char('s'), Key::Char('y'), Key::Char('q')] {
            app.handle(key, &mut ui).unwrap();
        }
        // The branch moves on the remote behind our tracking ref: the delete's
        // lease no longer matches what is there and the remote refuses it.
        git_in(&origin, &["branch", "-f", "work-0001-feature", "main"]);

        app.handle(Key::Char('p'), &mut ui).unwrap();

        assert!(app.prompt.is_none(), "the sweep must not ask");
        assert!(
            git_in(&origin, &["rev-parse", "--verify", "work-0001-feature"])
                .trim()
                .len()
                >= 40,
            "the branch went despite the refusal"
        );
        assert_eq!(
            app.landed.len(),
            1,
            "the landing was dropped by a refused delete"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A push some remotes reject still published to the others; those are
    /// done with their copy of the branch even though the push was not all_ok.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_partial_push_still_sweeps_the_remotes_it_reached() {
        let (root, work) = repo("partial-push");
        git_in(
            &work,
            &[
                "remote",
                "add",
                "backup",
                &root.join("gone.git").to_string_lossy(),
            ],
        );
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        for key in [
            Key::Enter,
            Key::Char('s'),
            Key::Char('y'),
            Key::Char('q'),
            Key::Char('P'),
        ] {
            app.handle(key, &mut ui).unwrap();
        }

        let heads = git_in(
            &root.join("origin.git"),
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        );
        assert!(
            !heads.contains("work-0001-feature"),
            "the reached remote kept it: {heads}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// `p` needs one remote to mean. With several and none distinguished, or
    /// none reachable by a push at all, it must say so and raise nothing.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn p_says_why_when_there_is_no_single_remote_to_push_to() {
        let (root, work) = repo("push-refusals");
        let mirror = root.join("mirror.git");
        git_in(
            &root,
            &["init", "--bare", "-b", "main", &mirror.to_string_lossy()],
        );
        git_in(
            &work,
            &["remote", "add", "mirror", &mirror.to_string_lossy()],
        );
        git_in(&work, &["remote", "rename", "origin", "upstream"]);
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        app.handle(Key::Char('p'), &mut ui).unwrap();
        assert_eq!(app.status, "no default remote — P pushes to all of them");
        assert!(
            app.prompt.is_none(),
            "an ambiguous p must not raise a confirmation"
        );

        // A push url of `no_push` is the "never push here" convention: with
        // every target marked, P has nowhere to go either.
        for name in ["upstream", "mirror"] {
            git_in(&work, &["remote", "set-url", "--push", name, "no_push"]);
        }
        app.handle(Key::Char('P'), &mut ui).unwrap();
        assert!(
            app.status.starts_with("every target is marked no_push"),
            "{}",
            app.status
        );
        assert!(app.prompt.is_none(), "there was nothing to confirm");

        for name in ["upstream", "mirror"] {
            git_in(&work, &["remote", "remove", name]);
        }
        app.handle(Key::Char('p'), &mut ui).unwrap();
        assert_eq!(app.status, "no remotes configured");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Cleanup rides on the push, not the land — and one push can publish
    /// several landings, so every branch waiting on it goes in the same sweep.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn every_branch_landed_before_the_push_is_deleted_after_it() {
        let (root, work) = repo("cleanup-queue");
        let origin = root.join("origin.git");
        // A second branch touching a different file, so landing both cannot
        // conflict, published the same way the first one is.
        git_in(&work, &["checkout", "-b", "work-0002-second"]);
        std::fs::write(work.join("g"), "gee\n").unwrap();
        git_in(&work, &["add", "g"]);
        git_in(&work, &["commit", "-m", "second: step"]);
        git_in(&work, &["push", "origin", "work-0002-second"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0002-second"]);
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        for name in ["work-0001-feature", "work-0002-second"] {
            app.sel = app
                .view
                .iter()
                .position(|&i| {
                    app.branches
                        .get(i)
                        .is_some_and(|b| b.refname.ends_with(name))
                })
                .unwrap();
            for key in [Key::Enter, Key::Char('s'), Key::Char('y'), Key::Char('q')] {
                app.handle(key, &mut ui).unwrap();
            }
        }
        assert!(
            app.prompt.is_none(),
            "two landings must still not have prompted"
        );

        app.handle(Key::Char('p'), &mut ui).unwrap();

        assert!(app.prompt.is_none(), "the sweep must not ask");
        let heads = git_in(
            &origin,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        );
        assert!(
            !heads.contains("work-0001-feature"),
            "the first landing was skipped: {heads}"
        );
        assert!(
            !heads.contains("work-0002-second"),
            "the second landing was skipped: {heads}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The push publishes exactly the commit that was approved. If the base
    /// moved since it was read, nothing goes out.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_base_that_moved_since_the_approval_is_not_pushed() {
        let (root, work) = repo("stale-approval");
        let git = Git::discover(&work).unwrap();
        let remotes = git.remotes().unwrap();
        let approved = git_in(&work, &["rev-parse", "HEAD"]).trim().to_string();
        // The base is now something else than what the caller approved.
        std::fs::write(work.join("f"), "moved\n").unwrap();
        git_in(&work, &["commit", "-am", "someone else's commit"]);

        let pushed = land::push_all(&git, "main", &approved, &remotes).unwrap();
        let text = pushed
            .log
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!pushed.all_ok, "{text}");
        assert_eq!(pushed.count(), 0, "{text}");
        assert!(text.contains("refusing to push"), "{text}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// `remote.<name>.skipPushAll` is `P`'s opt-out and nothing else's: `p`
    /// asks for one named remote, and naming it is the whole of the decision.
    /// Both halves in one test, because either alone would pass on a shell
    /// that had simply stopped pushing to that remote.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_remote_can_opt_out_of_push_all_without_opting_out_of_a_push_that_names_it() {
        let (root, work) = repo("skip-pushall");
        let laptop = root.join("laptop.git");
        git_in(
            &root,
            &["init", "--bare", "-b", "main", &laptop.to_string_lossy()],
        );
        git_in(
            &work,
            &["remote", "add", "laptop", &laptop.to_string_lossy()],
        );
        git_in(&work, &["config", "remote.laptop.skipPushAll", "true"]);
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        app.handle(Key::Char('P'), &mut ui).unwrap();

        let log = app
            .log
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            log.contains("laptop left out: remote.laptop.skipPushAll is set"),
            "the pane must say which remote it left out, and why:\n{log}"
        );
        assert!(
            !log.contains("==> laptop"),
            "P pushed to the opted-out remote:\n{log}"
        );
        let heads = git_in(
            &laptop,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        );
        assert!(
            heads.trim().is_empty(),
            "P published to the opted-out remote: {heads}"
        );

        // Same remote, now the base's own: `p` names it, so it goes. `q` first
        // — the push left the pane up, where `p` is a scroll.
        git_in(&work, &["config", "branch.main.remote", "laptop"]);
        for key in [Key::Char('q'), Key::Char('p')] {
            app.handle(key, &mut ui).unwrap();
        }

        let heads = git_in(
            &laptop,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        );
        assert!(
            heads.contains("main"),
            "p must reach the remote it names: {heads}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Nothing left to push is the case where the reason matters MOST, and it
    /// is the one that used to return before the pane had it: a value git could
    /// not read would have been reported as an opt-out somebody chose, with the
    /// diagnostic naming it nowhere on screen.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_push_all_with_nothing_left_to_push_still_names_what_it_left_out() {
        let (root, work) = repo("skip-pushall-none");
        git_in(&work, &["config", "remote.origin.skipPushAll", "sometimes"]);
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        app.handle(Key::Char('P'), &mut ui).unwrap();

        assert_eq!(app.status, "every remote was left out — nothing to push");
        let log = app
            .log
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            log.contains("origin left out:"),
            "the pane must name the remote:\n{log}"
        );
        assert!(
            log.contains("sometimes"),
            "git's diagnostic must reach the pane:\n{log}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Nothing is confirmed any more, so the pane is the whole record of what
    /// went out: the commit, the remotes, and what each of them lacked.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn the_push_pane_records_the_remotes_and_commits_it_published() {
        let (root, work) = repo("push-names");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        for key in [
            Key::Enter,
            Key::Char('s'),
            Key::Char('y'),
            Key::Char('q'),
            Key::Char('p'),
        ] {
            app.handle(key, &mut ui).unwrap();
        }

        // The whole buffer, not the frame: the pane parks on its tail, and by
        // the time the sweep has run the plan has scrolled off a 24-row screen.
        let log = app
            .log
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            log.contains("pushing main at"),
            "the commit is not named:\n{log}"
        );
        assert!(log.contains("to: origin"), "remotes not named:\n{log}");
        assert!(
            log.contains("as of the last fetch"),
            "the pane must date its data:\n{log}"
        );
        assert!(
            log.contains("feature: step"),
            "the commits are not named:\n{log}"
        );
        assert!(
            log.contains("published main to 1 remote"),
            "the outcome is not named:\n{log}"
        );
        assert!(
            log.contains("deleted work-0001-feature"),
            "the sweep is not recorded:\n{log}"
        );
        // The pane is titled by what is happening, not by a question nobody is
        // asked: `run_push` sets the title before the frame it draws over the
        // network call, and `run_delete` before its own.
        assert_eq!(app.log_title, "deleting work-0001-feature from the remotes");
        assert!(
            !ui.frames.iter().any(|f| f.contains("push main ?")),
            "a frame was titled with a question nobody was asked"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A branch every reached remote has moved off is left alone and dropped
    /// from the queue. With nothing confirmed, the pane is the only thing that
    /// can say why, so it must say it.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_branch_that_moved_everywhere_is_left_alone_and_the_pane_says_so() {
        let (root, work) = repo("sweep-diverged");
        let origin = root.join("origin.git");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        for key in [Key::Enter, Key::Char('s'), Key::Char('y'), Key::Char('q')] {
            app.handle(key, &mut ui).unwrap();
        }
        // Someone pushes to the branch after it was reviewed, and we see it:
        // the copy on origin is no longer the commit the landing took.
        git_in(&origin, &["branch", "-f", "work-0001-feature", "main"]);
        git_in(&work, &["fetch", "origin"]);

        app.handle(Key::Char('p'), &mut ui).unwrap();

        let log = app
            .log
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            log.contains("origin/work-0001-feature is not the landed commit"),
            "the skip must be reported, not silent:\n{log}"
        );
        assert!(
            git_in(&origin, &["rev-parse", "--verify", "work-0001-feature"])
                .trim()
                .len()
                >= 40,
            "a branch that moved off the landing was deleted"
        );
        assert!(
            app.landed.is_empty(),
            "nothing can be deleted for it, so it must not requeue"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// `D` on a branch the PUBLISHED base already carries deletes it on the
    /// keystroke: the confirmation exists to protect work, and this row has
    /// none to lose — the same tidy-up the post-push sweep does unasked. Held
    /// to a DIFFERENCE rather than a constant by the branch beside it, whose
    /// one commit is its own and which still stops to ask.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn d_deletes_a_branch_the_pushed_base_carries_without_asking() {
        let (root, work) = repo("d-landed");
        // A second branch that never lands, so the two rows differ only in
        // whether the base carries what they hold.
        git_in(&work, &["checkout", "-b", "work-0002-open"]);
        std::fs::write(work.join("g"), "g\n").unwrap();
        git_in(&work, &["add", "g"]);
        git_in(&work, &["commit", "-m", "open: step"]);
        git_in(&work, &["push", "origin", "work-0002-open"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0002-open"]);
        // Landed by replay, so its remote copy survives under the old oids and
        // ancestry still counts it a commit ahead — the row this is about.
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0001-feature"]);
        // PUBLISHED, which is the half of the rule the local base cannot
        // stand for: until this push, origin's branch is the only copy of
        // that work origin has. Its own test is below.
        git_in(&work, &["push", "origin", "main"]);

        let mut app = app_on(&work);
        let mut ui = FakeUi::new();
        let row = |app: &App, name: &str| {
            app.view
                .iter()
                .position(|&i| app.branches.get(i).is_some_and(|b| b.refname == name))
        };
        app.sel = row(&app, "origin/work-0001-feature").unwrap();
        app.handle(Key::Char('D'), &mut ui).unwrap();

        assert!(
            app.prompt.is_none(),
            "a branch with nothing of its own must not ask"
        );
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert!(
            !refs.contains("work-0001-feature"),
            "it was not deleted: {refs}"
        );
        let log = app
            .log
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            log.contains("carries nothing already published"),
            "unrecorded delete:\n{log}"
        );
        // The proof is per remote, so the record names whose base vouched.
        assert!(
            log.contains("carried by origin/main"),
            "unattributed delete:\n{log}"
        );
        assert!(
            log.contains("deleted work-0001-feature from 1 remote"),
            "{log}"
        );

        // The other row is untouched by the rule: it asks, and answering
        // anything but yes keeps it. `q` first, because an unconfirmed delete
        // leaves the log pane up exactly as a push does.
        app.handle(Key::Char('q'), &mut ui).unwrap();
        app.sel = row(&app, "origin/work-0002-open").unwrap();
        app.handle(Key::Char('D'), &mut ui).unwrap();
        assert!(
            app.prompt.is_some(),
            "a branch carrying its own commit must ask"
        );
        app.handle(Key::Char('n'), &mut ui).unwrap();
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert!(
            refs.contains("work-0002-open"),
            "a kept branch was deleted: {refs}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The same branch as above with the last step left out: landed locally,
    /// not yet pushed. The A column reads `0` — a landing really would take
    /// nothing more — and origin's copy of the branch is still the only place
    /// origin has that work. Deleting it there loses the published copy while
    /// the base carrying it has not arrived anywhere, so this row asks.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn d_asks_where_the_landing_that_carries_the_branch_is_unpublished() {
        let (root, work) = repo("d-unpushed-base");
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0001-feature"]);

        let mut app = app_on(&work);
        let i = app
            .branches
            .iter()
            .position(|b| b.refname == "origin/work-0001-feature")
            .unwrap();
        // The cell reads 0, as it did in the pushed case: the difference this
        // is about is invisible from the row, which is why the delete asks git
        // rather than the row.
        assert_eq!(app.prospects.get(i).copied(), Some(git::Prospect::Nothing));

        app.sel = app.view.iter().position(|&v| v == i).unwrap();
        let mut ui = FakeUi::new();
        app.handle(Key::Char('D'), &mut ui).unwrap();

        assert!(
            app.prompt.is_some(),
            "origin's only copy of that work went unasked"
        );
        app.handle(Key::Char('n'), &mut ui).unwrap();
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert!(
            refs.contains("work-0001-feature"),
            "it was deleted anyway: {refs}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The half the missing prompt used to cover for free, and the same hazard
    /// `r` takes its drain for. An unconfirmed delete replaces the list with
    /// the log pane AND reloads it, so a batched `q D` arrives at a list whose
    /// rows have shifted up and deletes a branch nobody aimed at.
    ///
    /// Both rows here are ones `D` would not stop to ask about — which is what
    /// makes the second keystroke destructive rather than merely misaimed, and
    /// is exactly the state this repo is in the day after a batch of landings.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn keys_typed_behind_an_unconfirmed_delete_do_not_delete_a_second_branch() {
        let (root, work) = repo("d-typeahead");
        git_in(&work, &["checkout", "-b", "work-0002-second"]);
        std::fs::write(work.join("g"), "g\n").unwrap();
        git_in(&work, &["add", "g"]);
        git_in(&work, &["commit", "-m", "second: step"]);
        git_in(&work, &["push", "origin", "work-0002-second"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0002-second"]);
        // Both landed by replay and published, so both rows read 0 ahead.
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0001-feature"]);
        git_in(&work, &["cherry-pick", "origin/work-0002-second"]);
        git_in(&work, &["push", "origin", "main"]);

        let mut app = app_on(&work);
        let mut ui = FakeUi::new();
        let aimed = "origin/work-0001-feature";
        app.sel = app
            .view
            .iter()
            .position(|&i| app.branches.get(i).is_some_and(|b| b.refname == aimed))
            .unwrap();
        app.feed(
            vec![Key::Char('D'), Key::Char('q'), Key::Char('D')],
            &mut ui,
        )
        .unwrap();

        assert!(
            app.stale_typeahead(),
            "the keys typed before the delete must be dropped"
        );
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert!(
            !refs.contains("work-0001-feature"),
            "the aimed-at delete must still run: {refs}"
        );
        assert!(
            refs.contains("work-0002-second"),
            "a blind D reached a second branch: {refs}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// git hashes a commit's DIFF into its patch id, so every EMPTY commit
    /// hashes the same empty input and `--cherry-pick` drops the branch's
    /// against any empty commit the base happens to carry — a different commit
    /// that is no copy of it. The branch here holds td's own parking commit,
    /// the `Next:` block AGENTS.md puts a handover in, and the base carries an
    /// unrelated empty one; nothing but this ref has that message.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn d_asks_about_a_branch_whose_only_commit_is_empty() {
        let (root, work) = repo("d-empty-commit");
        git_in(&work, &["checkout", "-b", "work-0004-parked"]);
        git_in(
            &work,
            &[
                "commit",
                "--allow-empty",
                "-m",
                "parked\n\nNext: pick up at the parser",
            ],
        );
        git_in(&work, &["push", "origin", "work-0004-parked"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0004-parked"]);
        // The collision partner: an empty commit of the base's own, sharing the
        // branch's patch id and nothing else.
        git_in(
            &work,
            &[
                "commit",
                "--allow-empty",
                "-m",
                "main: an unrelated empty commit",
            ],
        );
        git_in(&work, &["push", "origin", "main"]);

        let git = Git::discover(&work).unwrap();
        let base = git.rev_parse("refs/remotes/origin/main").unwrap();
        let tip = git
            .rev_parse("refs/remotes/origin/work-0004-parked")
            .unwrap();
        assert!(
            !git.carries_nothing_new(&base, &tip).unwrap(),
            "an empty commit has no patch to be vouched for by"
        );

        let mut app = app_on(&work);
        app.sel = app
            .view
            .iter()
            .position(|&i| {
                app.branches
                    .get(i)
                    .is_some_and(|b| b.refname == "origin/work-0004-parked")
            })
            .unwrap();
        let mut ui = FakeUi::new();
        app.handle(Key::Char('D'), &mut ui).unwrap();

        assert!(
            app.prompt.is_some(),
            "a parking commit that exists nowhere else went unasked"
        );
        app.handle(Key::Char('n'), &mut ui).unwrap();
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert!(
            refs.contains("work-0004-parked"),
            "it was deleted anyway: {refs}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A graft file rewrites the PARENTS every proof here is built on, and
    /// `--no-replace-objects` does not cover it — it disables `refs/replace/`
    /// and grafts are loaded independently. Measured: a graft naming the
    /// branch's tip as a parent of the base takes the patch count from 1 to 0
    /// while the base's real tree holds none of it, which is the whole rule
    /// saying "already landed" about a commit on no other ref.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn d_asks_where_a_graft_has_rewritten_the_history_it_would_prove_against() {
        let (root, work) = repo("d-graft");
        // The base needs a parent of its own for the graft to keep, so that
        // the only thing the graft ADDS is the branch's tip.
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["push", "origin", "main"]);
        let base = git_in(&work, &["rev-parse", "refs/remotes/origin/main"])
            .trim()
            .to_string();
        let tip = git_in(
            &work,
            &["rev-parse", "refs/remotes/origin/work-0001-feature"],
        )
        .trim()
        .to_string();
        let target = land::DeleteTarget {
            remote: "origin".to_string(),
            oid: tip.clone(),
        };

        let app = app_on(&work);
        // Without the graft the branch is plainly unlanded, by the same count.
        assert!(!app.git.carries_nothing_new(&base, &tip).unwrap());

        // The graft claims the branch's tip is already a parent of the base.
        let parent = git_in(&work, &["rev-parse", &format!("{base}^")])
            .trim()
            .to_string();
        let dir = work.join(".git").join("info");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("grafts"), format!("{base} {parent} {tip}\n")).unwrap();

        // git now agrees the branch is landed — this is the hazard, not the fix.
        assert!(
            app.git.carries_nothing_new(&base, &tip).unwrap(),
            "the graft must actually fool the patch count, or this proves nothing"
        );
        // …and the rule refuses on the shape rather than believing it.
        assert!(
            app.git.graph_is_rewritten().unwrap(),
            "a graft file must be seen"
        );
        assert!(matches!(
            app.delete_takes_nothing(&target).unwrap(),
            Proof::Refused(why) if why.contains("grafted")
        ));

        let mut app = app_on(&work);
        app.sel = app
            .view
            .iter()
            .position(|&i| {
                app.branches
                    .get(i)
                    .is_some_and(|b| b.refname == "origin/work-0001-feature")
            })
            .unwrap();
        let mut ui = FakeUi::new();
        app.handle(Key::Char('D'), &mut ui).unwrap();
        assert!(
            app.prompt.is_some(),
            "a grafted history vouched for a delete"
        );
        app.handle(Key::Char('n'), &mut ui).unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    /// The filter's own drop, which is the third way rows move: `Esc` restores
    /// every row the filter had hidden, so the cursor lands on a branch the
    /// operator was not looking at — `f`'s prune hazard reached by typing
    /// rather than by fetching.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn keys_typed_behind_a_cleared_filter_do_not_delete_the_row_it_restored() {
        let (root, work) = repo("d-filter-typeahead");
        git_in(&work, &["checkout", "-b", "work-0002-second"]);
        std::fs::write(work.join("g"), "g\n").unwrap();
        git_in(&work, &["add", "g"]);
        git_in(&work, &["commit", "-m", "second: step"]);
        git_in(&work, &["push", "origin", "work-0002-second"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0002-second"]);
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0001-feature"]);
        git_in(&work, &["cherry-pick", "origin/work-0002-second"]);
        git_in(&work, &["push", "origin", "main"]);

        let mut app = app_on(&work);
        let mut ui = FakeUi::new();
        // Filter to one row, then clear it: every hidden row comes back and the
        // cursor is left over a different branch than the one it was on.
        app.feed(
            vec![Key::Char('/'), Key::Char('s'), Key::Char('e')],
            &mut ui,
        )
        .unwrap();
        assert_eq!(app.view.len(), 1, "the filter must actually hide a row");
        let before = git_in(&work, &["ls-remote", "--heads", "origin"]);
        app.feed(vec![Key::Esc, Key::Char('D')], &mut ui).unwrap();

        assert!(
            app.stale_typeahead(),
            "clearing a filter must drop what follows"
        );
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert_eq!(refs, before, "a blind D deleted a restored row: {refs}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// The reload's drop is not enough on its own, because it fires while the
    /// LOG is the pane being drawn: the operator never sees the list it
    /// rebuilt. The keystroke that reveals it is the `q` afterwards, in
    /// whatever batch the operator's typing puts it — here a SECOND one, which
    /// is the likelier timing, since the push they were waiting on has
    /// finished by the time they type again.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn keys_typed_after_a_sweep_do_not_delete_on_a_list_last_seen_before_it() {
        let (root, work) = repo("d-reveal-typeahead");
        git_in(&work, &["checkout", "-b", "work-0002-second"]);
        std::fs::write(work.join("g"), "g\n").unwrap();
        git_in(&work, &["add", "g"]);
        git_in(&work, &["commit", "-m", "second: step"]);
        git_in(&work, &["push", "origin", "work-0002-second"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0002-second"]);
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0002-second"]);
        git_in(&work, &["push", "origin", "main"]);

        let mut app = app_on(&work);
        let mut ui = FakeUi::new();
        app.sel = app
            .view
            .iter()
            .position(|&i| {
                app.branches
                    .get(i)
                    .is_some_and(|b| b.refname == "origin/work-0001-feature")
            })
            .unwrap();
        for key in [Key::Enter, Key::Char('r'), Key::Char('q')] {
            app.handle(key, &mut ui).unwrap();
        }
        // One batch lands the push and its sweep, and ends on the log pane.
        app.feed(vec![Key::Char('p')], &mut ui).unwrap();
        // The operator, having watched that finish, now types `q D` — a batch
        // of its own, against a list they last saw before any of it.
        app.feed(vec![Key::Char('q'), Key::Char('D')], &mut ui)
            .unwrap();

        assert!(
            app.stale_typeahead(),
            "revealing the list must drop what follows"
        );
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert!(
            refs.contains("work-0002-second"),
            "a blind D reached a second branch: {refs}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The reload's half of the same hazard, and the sharpest shape of it: `f`
    /// prunes, which is the one operation that REMOVES rows, and it is a
    /// network round trip — which is how a batch comes to have keys in it.
    /// No `q` is needed either, since the screen stays on the list, so `f D` is
    /// a pair somebody really types. Before `D` could delete unasked that
    /// misaimed one raised a misaimed prompt.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn keys_typed_behind_a_pruning_fetch_do_not_delete_the_row_that_moved_up() {
        let (root, work) = repo("d-fetch-typeahead");
        let origin = root.join("origin.git");
        // A second landed-and-published branch, so whatever the blind `D`
        // lands on would go unasked rather than merely misaimed.
        git_in(&work, &["checkout", "-b", "work-0002-second"]);
        std::fs::write(work.join("g"), "g\n").unwrap();
        git_in(&work, &["add", "g"]);
        git_in(&work, &["commit", "-m", "second: step"]);
        git_in(&work, &["push", "origin", "work-0002-second"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0002-second"]);
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0001-feature"]);
        git_in(&work, &["cherry-pick", "origin/work-0002-second"]);
        git_in(&work, &["push", "origin", "main"]);

        let mut app = app_on(&work);
        let mut ui = FakeUi::new();
        app.sel = app.view.len().saturating_sub(1);
        let survivors: Vec<String> = app
            .view
            .iter()
            .filter_map(|&i| app.branches.get(i))
            .map(|b| b.refname.clone())
            .collect();
        // Somebody else deletes a branch; the next fetch prunes it and every
        // row below it moves up under the cursor.
        git_in(
            &origin,
            &["update-ref", "-d", "refs/heads/work-0001-feature"],
        );

        app.feed(vec![Key::Char('f'), Key::Char('D')], &mut ui)
            .unwrap();

        assert!(
            app.stale_typeahead(),
            "keys typed behind a pruning fetch must be dropped"
        );
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        for name in survivors
            .iter()
            .filter(|n| !n.ends_with("work-0001-feature"))
        {
            let short = name.rsplit('/').next().unwrap_or_default();
            assert!(refs.contains(short), "a blind D deleted {short}: {refs}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// The cell asks something the proofs do not: `merge_tree` against the
    /// base's TIP, where a patch count is about diffs anywhere in its history.
    /// So a row describing an oid that is no longer the tip drops that
    /// conjunct — the refname still matches, and nothing else would notice.
    ///
    /// The branch here is a change whose patch the base carries, on a base that
    /// went on to REVERT it. Deleting it would lose no CONTENT: the base's own
    /// history holds the commit that made the same change, which is why this is
    /// a test about the cell rather than about data. What it pins is that the
    /// cell is a promise to a PERSON — a number in the A column means a prompt —
    /// and that the promise is kept against the tip the row actually describes,
    /// not against whatever another agent's fetch has since made it, since one
    /// `.git` is shared.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn d_asks_where_the_row_describes_a_tip_that_has_since_moved() {
        let (root, work) = repo("d-stale-tip");
        let forked = git_in(&work, &["rev-parse", "HEAD"]).trim().to_string();
        // The base takes a change and then REVERTS it: the patch stays in its
        // history while the content leaves its tree.
        std::fs::write(work.join("f"), "three\n").unwrap();
        git_in(&work, &["commit", "-am", "base: change to three"]);
        std::fs::write(work.join("f"), "one\n").unwrap();
        git_in(&work, &["commit", "-am", "base: and back to one"]);
        git_in(&work, &["push", "origin", "main"]);
        // The branch makes that same change, from where the base was before it.
        git_in(&work, &["checkout", "-b", "work-0003-tree", &forked]);
        std::fs::write(work.join("f"), "three\n").unwrap();
        git_in(
            &work,
            &["commit", "-am", "tree: the same change, on its own line"],
        );
        git_in(&work, &["push", "origin", "work-0003-tree"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0003-tree"]);

        let mut app = app_on(&work);
        let i = app
            .branches
            .iter()
            .position(|b| b.refname == "origin/work-0003-tree")
            .unwrap();
        let target = land::DeleteTarget {
            remote: "origin".to_string(),
            oid: app
                .git
                .remote_branch_oid("origin", "work-0003-tree")
                .unwrap()
                .unwrap(),
        };
        // The patch proof passes: this row is refused by the TREE alone.
        assert!(
            matches!(
                app.delete_takes_nothing(&target).unwrap(),
                Proof::Carried(_)
            ),
            "the patch count must be 0"
        );
        app.sel = app.view.iter().position(|&v| v == i).unwrap();

        // Forge the staleness the reload window really produces: the row keeps
        // its name and its old, landed-looking verdict while the tip moves on.
        if let Some(b) = app.branches.get_mut(i) {
            b.commit = "0".repeat(40);
        }
        if let Some(p) = app.prospects.get_mut(i) {
            *p = git::Prospect::Nothing;
        }
        let mut ui = FakeUi::new();
        app.handle(Key::Char('D'), &mut ui).unwrap();

        assert!(
            app.prompt.is_some(),
            "a row describing another tip vouched for a delete"
        );
        app.handle(Key::Char('n'), &mut ui).unwrap();
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert!(
            refs.contains("work-0003-tree"),
            "it was deleted anyway: {refs}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// `D` deletes a landed ROLLING branch's remote copy unasked, where the
    /// post-push sweep refuses the same branch. The message argues that
    /// asymmetry at length, so it is pinned rather than left to be re-derived:
    /// the sweep's refusal is for an unasked pass over branches nobody named,
    /// and what `D` removes is the remote copy only.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn d_deletes_a_landed_rolling_branch_where_the_sweep_would_keep_it() {
        let (root, work) = repo("d-rolling");
        git_in(&work, &["checkout", "-b", "work-rolling"]);
        std::fs::write(work.join("g"), "g\n").unwrap();
        git_in(&work, &["add", "g"]);
        git_in(&work, &["commit", "-m", "rolling: step"]);
        git_in(&work, &["push", "origin", "work-rolling"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-rolling"]);
        git_in(&work, &["push", "origin", "main"]);
        assert!(
            git::is_rolling("work-rolling"),
            "the fixture must be a rolling branch"
        );

        let mut app = app_on(&work);
        app.sel = app
            .view
            .iter()
            .position(|&i| {
                app.branches
                    .get(i)
                    .is_some_and(|b| b.refname == "origin/work-rolling")
            })
            .unwrap();
        let mut ui = FakeUi::new();
        app.handle(Key::Char('D'), &mut ui).unwrap();

        assert!(
            app.prompt.is_none(),
            "an explicit ask on a landed branch must not stop to ask"
        );
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert!(
            !refs.contains("work-rolling"),
            "the remote copy must go: {refs}"
        );
        // The local branch is untouched, which is what makes this safe to do to
        // a workstream that is still going: its next push recreates the remote.
        let local = git_in(&work, &["branch", "--list", "work-rolling"]);
        assert!(
            local.contains("work-rolling"),
            "the local branch was taken too: {local:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The promise the A column makes to a person: a number there means a
    /// prompt. A landing published by SOMEBODY ELSE is where the cell and the
    /// proof part company — the remote's base carries the branch while this
    /// repo's does not — and nothing would be lost by deleting, which is why
    /// the cell is a condition on top of the proof rather than a replacement
    /// for it. The row still says there is work here, so it is still asked
    /// about.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn d_asks_about_a_row_whose_own_column_still_counts_the_work() {
        let (root, work) = repo("d-landed-elsewhere");
        // Somebody else's landing, arriving on the remote without this repo's
        // base moving: pushed from a branch that is thrown away after.
        git_in(&work, &["checkout", "-b", "tmp-land"]);
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0001-feature"]);
        git_in(&work, &["push", "origin", "tmp-land:main"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "tmp-land"]);

        let mut app = app_on(&work);
        let i = app
            .branches
            .iter()
            .position(|b| b.refname == "origin/work-0001-feature")
            .unwrap();
        // The proof holds — origin's own base carries it — and the cell does
        // not, which is the whole of this test.
        let target = land::DeleteTarget {
            remote: "origin".to_string(),
            oid: app
                .git
                .remote_branch_oid("origin", "work-0001-feature")
                .unwrap()
                .unwrap(),
        };
        let Proof::Carried(proved) = app.delete_takes_nothing(&target).unwrap() else {
            panic!("origin's base must carry it")
        };
        assert_eq!(
            Some(proved),
            app.git.remote_branch_oid("origin", "main").unwrap(),
            "the proof must name the base it held against"
        );
        let cell = counts_cell(app.branches.get(i).unwrap(), *app.prospects.get(i).unwrap());
        assert!(
            !cell.starts_with("0/"),
            "the column must still count the work: {cell}"
        );

        app.sel = app.view.iter().position(|&v| v == i).unwrap();
        let mut ui = FakeUi::new();
        app.handle(Key::Char('D'), &mut ui).unwrap();

        assert!(
            app.prompt.is_some(),
            "a row reading {cell} vanished unasked"
        );
        // And the pane says WHY it is asking, which is what the key list
        // promises — this is the commonest refusal there is, so a silent one
        // here would make that promise false for nearly every prompt.
        assert!(
            app.log
                .iter()
                .any(|l| l.text.contains("still counts commits")),
            "the pane must name the check that refused: {:?}",
            app.log.iter().map(|l| l.text.as_str()).collect::<Vec<_>>()
        );
        app.handle(Key::Char('n'), &mut ui).unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    /// The drain belongs to the DELETE, not to the keystroke that skipped a
    /// prompt: `p`'s post-push sweep deletes and reloads with no prompt at all,
    /// and it is the integrator's ordinary key. Before `D` could delete
    /// unasked, a blind one behind a sweep opened a misaimed prompt; now it
    /// would delete a misaimed branch.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn keys_typed_behind_a_swept_delete_do_not_delete_a_second_branch() {
        let (root, work) = repo("d-sweep-typeahead");
        git_in(&work, &["checkout", "-b", "work-0002-second"]);
        std::fs::write(work.join("g"), "g\n").unwrap();
        git_in(&work, &["add", "g"]);
        git_in(&work, &["commit", "-m", "second: step"]);
        git_in(&work, &["push", "origin", "work-0002-second"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0002-second"]);
        // Landed and published, so `D` on it would go unasked — the row the
        // blind keystroke lands on once the sweep has shortened the list.
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0002-second"]);
        git_in(&work, &["push", "origin", "main"]);

        let mut app = app_on(&work);
        let mut ui = FakeUi::new();
        // Land the OTHER branch and publish it, which sweeps its remote copy.
        app.sel = app
            .view
            .iter()
            .position(|&i| {
                app.branches
                    .get(i)
                    .is_some_and(|b| b.refname == "origin/work-0001-feature")
            })
            .unwrap();
        for key in [Key::Enter, Key::Char('r'), Key::Char('q')] {
            app.handle(key, &mut ui).unwrap();
        }
        app.feed(
            vec![Key::Char('p'), Key::Char('q'), Key::Char('D')],
            &mut ui,
        )
        .unwrap();

        assert!(
            app.stale_typeahead(),
            "keys typed behind a swept delete must be dropped"
        );
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert!(
            refs.contains("work-0002-second"),
            "a blind D reached a second branch: {refs}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The proof rests on a base the tracking ref says the remote carries, and
    /// the delete's lease pins the branch going away rather than that base. So
    /// a remote whose base is rewound after the last fetch — here, back past
    /// the landing that carried the branch — leaves a ref this would otherwise
    /// vouch for and a remote that no longer has the work anywhere else.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn d_asks_where_the_remote_has_rewound_the_base_since_the_last_fetch() {
        let (root, work) = repo("d-rewound");
        let origin = root.join("origin.git");
        let published = git_in(&work, &["rev-parse", "origin/main"])
            .trim()
            .to_string();
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0001-feature"]);
        git_in(&work, &["push", "origin", "main"]);
        // Fetched, so the tracking ref records a base that carries the branch.
        let tracked = git_in(&work, &["rev-parse", "origin/main"])
            .trim()
            .to_string();
        assert_ne!(
            tracked, published,
            "the landing must be on the tracking ref"
        );
        // …and then the remote goes back past it, behind this repo's back.
        git_in(&origin, &["update-ref", "refs/heads/main", &published]);

        let git = Git::discover(&work).unwrap();
        assert_eq!(
            git.live_remote_branch_oid("origin", "main").unwrap(),
            Some(published),
            "the remote's own answer must not come from the tracking ref"
        );

        let mut app = app_on(&work);
        app.sel = app
            .view
            .iter()
            .position(|&i| {
                app.branches
                    .get(i)
                    .is_some_and(|b| b.refname == "origin/work-0001-feature")
            })
            .unwrap();
        let mut ui = FakeUi::new();
        app.handle(Key::Char('D'), &mut ui).unwrap();

        assert!(
            app.prompt.is_some(),
            "a base the remote no longer has vouched for a delete"
        );
        app.handle(Key::Char('n'), &mut ui).unwrap();
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert!(
            refs.contains("work-0001-feature"),
            "it was deleted anyway: {refs}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// `remote.<name>.pushurl` sends the delete somewhere the tracking refs
    /// describe nothing about, so every ref this reads — the target oid, the
    /// lease, the base that is supposed to carry the work — is about a
    /// different repository than the one losing the branch. Nothing here can
    /// prove anything about that one, so the skip is refused on the shape.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn d_asks_where_a_push_would_not_reach_the_repository_it_read() {
        let (root, work) = repo("d-pushurl");
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0001-feature"]);
        git_in(&work, &["push", "origin", "main"]);
        // Everything above is the case that skips; this one line is the whole
        // difference, and it is invisible to every ref the rule reads.
        let elsewhere = root.join("elsewhere.git");
        git_in(
            &root,
            &["init", "--bare", "-b", "main", &elsewhere.to_string_lossy()],
        );
        git_in(
            &work,
            &[
                "config",
                "remote.origin.pushurl",
                &elsewhere.to_string_lossy(),
            ],
        );

        let git = Git::discover(&work).unwrap();
        assert!(!git.push_reaches_fetch_url("origin").unwrap());
        // The same hole through the other door: one URL, and a `receivepack`
        // choosing what runs at the end of it. Asserted with the pushurl put
        // back, so it is this config alone that refuses.
        git_in(&work, &["config", "--unset", "remote.origin.pushurl"]);
        assert!(
            git.push_reaches_fetch_url("origin").unwrap(),
            "the URLs must agree again"
        );
        git_in(
            &work,
            &["config", "remote.origin.receivepack", "git-receive-pack"],
        );
        assert!(
            !git.push_reaches_fetch_url("origin").unwrap(),
            "a custom receivepack must refuse"
        );
        git_in(&work, &["config", "--unset", "remote.origin.receivepack"]);
        git_in(
            &work,
            &["config", "remote.origin.uploadpack", "git-upload-pack"],
        );
        assert!(
            !git.push_reaches_fetch_url("origin").unwrap(),
            "a custom uploadpack must refuse"
        );
        git_in(&work, &["config", "--unset", "remote.origin.uploadpack"]);
        git_in(
            &work,
            &[
                "config",
                "remote.origin.pushurl",
                &elsewhere.to_string_lossy(),
            ],
        );

        let mut app = app_on(&work);
        app.sel = app
            .view
            .iter()
            .position(|&i| {
                app.branches
                    .get(i)
                    .is_some_and(|b| b.refname == "origin/work-0001-feature")
            })
            .unwrap();
        let mut ui = FakeUi::new();
        app.handle(Key::Char('D'), &mut ui).unwrap();

        assert!(
            app.prompt.is_some(),
            "a delete aimed at an unread repository went unasked"
        );
        app.handle(Key::Char('n'), &mut ui).unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    /// A branch whose commits change nothing NET reads `0` in the A column —
    /// a landing really would take nothing from it — and must still be asked
    /// about, because its commits, and the messages and records they carry, are
    /// on no other ref. The delete's question is about the OIDs, not about that
    /// cell, and this is the row where the two part company.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn d_asks_about_a_branch_whose_commits_are_upstream_nowhere() {
        let (root, work) = repo("d-empty-net");
        git_in(&work, &["checkout", "-b", "work-0003-net"]);
        std::fs::write(work.join("x"), "x\n").unwrap();
        git_in(&work, &["add", "x"]);
        git_in(&work, &["commit", "-m", "net: add x"]);
        std::fs::remove_file(work.join("x")).unwrap();
        git_in(&work, &["commit", "-am", "net: and take it away"]);
        git_in(&work, &["push", "origin", "work-0003-net"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0003-net"]);

        let mut app = app_on(&work);
        let i = app
            .branches
            .iter()
            .position(|b| b.refname == "origin/work-0003-net")
            .unwrap();
        // The cell really does read 0 — the merge is main's own tree — so this
        // is the disagreement and not some other branch.
        assert_eq!(app.prospects.get(i).copied(), Some(git::Prospect::Nothing));
        let cell = counts_cell(app.branches.get(i).unwrap(), git::Prospect::Nothing);
        assert!(
            cell.starts_with("0/"),
            "the cell must read zero, or this is another row: {cell}"
        );

        app.sel = app.view.iter().position(|&v| v == i).unwrap();
        let mut ui = FakeUi::new();
        app.handle(Key::Char('D'), &mut ui).unwrap();

        assert!(
            app.prompt.is_some(),
            "two commits that exist nowhere else went unasked"
        );
        app.handle(Key::Char('n'), &mut ui).unwrap();
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert!(
            refs.contains("work-0003-net"),
            "it was deleted anyway: {refs}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The cell's own rule, which the delete no longer shares: a count PROVED
    /// zero, or ancestry reporting none. An UNKNOWN count is not zero — `?/?`
    /// is a branch nothing here can vouch for.
    #[test]
    fn the_ahead_cell_reads_zero_only_where_a_landing_takes_nothing() {
        assert!(
            takes_nothing(&listed(Some((3, 8))), git::Prospect::Nothing),
            "landed"
        );
        assert!(
            takes_nothing(&listed(Some((0, 8))), git::Prospect::Outstanding),
            "none ahead"
        );
        assert!(!takes_nothing(
            &listed(Some((3, 8))),
            git::Prospect::Outstanding
        ));
        assert!(!takes_nothing(
            &listed(Some((3, 8))),
            git::Prospect::Conflicted
        ));
        assert!(
            !takes_nothing(&listed(None), git::Prospect::Outstanding),
            "unknown is not zero"
        );
        for (b, p) in [
            (listed(Some((3, 8))), git::Prospect::Nothing),
            (listed(Some((0, 8))), git::Prospect::Outstanding),
            (listed(Some((3, 8))), git::Prospect::Outstanding),
            (listed(None), git::Prospect::Outstanding),
            (listed(None), git::Prospect::Nothing),
        ] {
            assert_eq!(
                counts_cell(&b, p).starts_with("0/"),
                takes_nothing(&b, p),
                "cell {} disagrees with its own rule",
                counts_cell(&b, p)
            );
        }
    }

    /// The whole point of the flag: a batch that raises a prompt must not also
    /// answer it. `Dy` arriving in one read may not delete anything.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_batch_that_raises_a_prompt_does_not_also_answer_it() {
        let (root, work) = repo("batch-dy");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        app.feed(vec![Key::Char('D'), Key::Char('y')], &mut ui)
            .unwrap();

        assert!(
            app.prompt.is_some(),
            "the prompt was consumed by its own batch"
        );
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert!(
            refs.contains("work-0001-feature"),
            "the branch was deleted: {refs}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The refresh an integrator reaches for constantly must not depend on every
    /// mirror being reachable: `f` goes to the base's remote alone, and only `F`
    /// reaches the one that is down.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn f_fetches_only_the_base_remote_and_capital_f_sweeps_them_all() {
        let (root, work) = repo("fetch-default");
        // A branch only a fetch of origin can discover, plus a mirror that is
        // not there — pointed at a path that was never initialised.
        git_in(
            &root.join("origin.git"),
            &["branch", "work-0002-later", "main"],
        );
        git_in(
            &work,
            &[
                "remote",
                "add",
                "backup",
                &root.join("gone.git").to_string_lossy(),
            ],
        );
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        app.handle(Key::Char('f'), &mut ui).unwrap();

        assert_eq!(
            app.status, "fetched origin",
            "f must not have swept every remote"
        );
        assert!(
            app.branches
                .iter()
                .any(|b| b.refname == "origin/work-0002-later"),
            "f did not actually fetch origin"
        );

        app.handle(Key::Char('F'), &mut ui).unwrap();

        assert!(
            app.status.starts_with("fetch failed"),
            "F must reach the broken mirror: {}",
            app.status
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Which remote `f` means. Guessing wrong would refresh a mirror while the
    /// list keeps showing a stale copy of the remote that is landed to.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn the_default_remote_is_the_one_the_base_tracks() {
        let (root, work) = repo("default-remote");
        let git = Git::discover(&work).unwrap();
        let remote = |name: &str| DefaultRemote::Remote(name.to_string());
        assert_eq!(git.default_remote("main").unwrap(), remote("origin"));

        let mirror = root.join("mirror.git");
        git_in(
            &root,
            &["init", "--bare", "-b", "main", &mirror.to_string_lossy()],
        );
        git_in(
            &work,
            &["remote", "add", "mirror", &mirror.to_string_lossy()],
        );
        git_in(&work, &["config", "branch.main.remote", "mirror"]);
        assert_eq!(git.default_remote("main").unwrap(), remote("mirror"));

        // `.` means the base tracks a LOCAL branch: not a remote, so origin.
        git_in(&work, &["config", "branch.main.remote", "."]);
        assert_eq!(git.default_remote("main").unwrap(), remote("origin"));

        // A left-behind name (the remote was renamed or removed) is not a
        // remote either — and a URL, which bare `git fetch` would take, has no
        // tracking refs to prune.
        git_in(&work, &["config", "branch.main.remote", "gone"]);
        assert_eq!(git.default_remote("main").unwrap(), remote("origin"));
        git_in(
            &work,
            &["config", "branch.main.remote", &mirror.to_string_lossy()],
        );
        assert_eq!(git.default_remote("main").unwrap(), remote("origin"));

        // Several remotes, none of them origin and none tracked: nothing is
        // distinguished, so `f` says so rather than picking one.
        git_in(&work, &["config", "--unset", "branch.main.remote"]);
        git_in(&work, &["remote", "rename", "origin", "upstream"]);
        assert_eq!(
            git.default_remote("main").unwrap(),
            DefaultRemote::Ambiguous
        );

        git_in(&work, &["remote", "remove", "mirror"]);
        assert_eq!(git.default_remote("main").unwrap(), remote("upstream"));

        git_in(&work, &["remote", "remove", "upstream"]);
        assert_eq!(
            git.default_remote("main").unwrap(),
            DefaultRemote::NoRemotes
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// With no remote to single out, `f` must say so and run no fetch at all:
    /// falling through to every remote is exactly what `F` is for, and in a
    /// repo with no remotes `git fetch --all` succeeds having done nothing,
    /// which would paint a green "fetched" over a no-op.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn f_without_a_default_remote_fetches_nothing_and_says_which_case_it_is() {
        let (root, work) = repo("no-default");
        // A branch that only a fetch would bring in — none must arrive below.
        git_in(
            &root.join("origin.git"),
            &["branch", "work-0002-later", "main"],
        );
        let mirror = root.join("mirror.git");
        git_in(
            &root,
            &["init", "--bare", "-b", "main", &mirror.to_string_lossy()],
        );
        git_in(
            &work,
            &["remote", "add", "mirror", &mirror.to_string_lossy()],
        );
        git_in(&work, &["remote", "rename", "origin", "upstream"]);
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        app.handle(Key::Char('f'), &mut ui).unwrap();

        assert_eq!(app.status, "no default remote — F fetches all of them");
        assert!(
            !app.branches
                .iter()
                .any(|b| b.refname.ends_with("work-0002-later")),
            "f fetched despite having no default remote"
        );

        for name in ["mirror", "upstream"] {
            git_in(&work, &["remote", "remove", name]);
        }
        app.handle(Key::Char('f'), &mut ui).unwrap();

        assert_eq!(
            app.status, "no remotes configured",
            "a no-op must not read as a refresh"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Typeahead must not answer a confirmation the user has not seen. The loop
    /// stops feeding a read batch once a prompt is raised; this pins the flag
    /// that makes it stop.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_batched_keystroke_cannot_answer_the_prompt_it_raised() {
        let (root, work) = repo("batched");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        app.handle(Key::Char('D'), &mut ui).unwrap();
        assert!(
            app.stale_typeahead(),
            "D must raise a prompt the loop then stops on"
        );
        assert!(app.prompt.is_some());

        // And the prompt is only answerable after the typeahead was dropped.
        app.settle_prompt(&mut ui).unwrap();
        assert_eq!(
            ui.drains, 1,
            "the input must be drained before the answer is read"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A drain that did not happen leaves the inputs typed before the prompt
    /// to answer it. It must surface as an error, not be read past.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_failed_drain_is_an_error_not_a_quiet_exit() {
        let (root, work) = repo("drain-fail");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();
        ui.drain_fails = true;

        app.handle(Key::Char('D'), &mut ui).unwrap();
        assert!(
            app.settle_prompt(&mut ui).is_err(),
            "a failed drain must propagate"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The base branch is never a delete candidate, whatever row is selected.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn the_base_branch_is_refused_before_any_prompt() {
        let (root, work) = repo("base-refused");
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();

        app.offer_delete("origin/main", &mut ui).unwrap();
        assert!(
            app.prompt.is_none(),
            "no confirmation may be offered for the base"
        );
        assert!(
            app.status.contains("base branch"),
            "status was {:?}",
            app.status
        );
        // The refusal is THIS one, not `land::delete_branch`'s. Both leave the
        // ref standing and neither raises a prompt, so a surviving `main` and
        // an unset prompt cannot tell them apart — what can is that the plan
        // pane was never opened, which is only true if the early return ran
        // before the rule below it.
        assert!(
            matches!(app.screen, Screen::List),
            "a delete pane was opened for the base"
        );
        assert!(
            app.log.is_empty(),
            "the base reached the plan: {:?}",
            app.log.len()
        );
        let refs = git_in(&work, &["ls-remote", "--heads", "origin"]);
        assert!(refs.contains("main"), "the base was deleted: {refs}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_long_branch_name_is_clipped_to_its_column() {
        assert_eq!(clip_cols("short", 10), ("short".to_string(), 5));
        assert_eq!(
            clip_cols("origin/work-0001-a-very-long-name", 12).0,
            "origin/work\u{2026}"
        );
        assert_eq!(clip_cols("exactlyten", 10), ("exactlyten".to_string(), 10));
        assert_eq!(clip_cols("origin/wörk-über-lang", 10).1, 10);
        assert_eq!(clip_cols("abc", 0), (String::new(), 0));
    }

    /// The name column is the window's cells, one a scalar: nine CJK glyphs
    /// are nine cells and are clipped like any other nine-cell name.
    #[test]
    fn a_wide_branch_name_is_measured_in_cells() {
        let (text, cols) = clip_cols("日本語日本語日本語", 8);
        assert_eq!(cols, 8);
        assert_eq!(text, "日本語日本語日\u{2026}");
        assert_eq!(clip_cols("日本語日本語日本語", 9).1, 9);
    }

    /// The column must be sized in the same unit it is clipped and padded in,
    /// or a name is clipped to make room it did not need.
    #[test]
    fn the_name_column_is_sized_in_cells_too() {
        let wide = "origin/日本語日本語日本語".to_string();
        let width = name_column([&wide].into_iter());
        assert_eq!(width, view::sanitize(&wide, MAX_NAME_COL).1);
        assert_eq!(
            clip_cols(&wide, width).0,
            wide,
            "sized right, it should not clip"
        );

        assert_eq!(
            name_column([].into_iter()),
            20,
            "no branches: a sane default"
        );
        assert_eq!(
            name_column([&"ab".to_string()].into_iter()),
            12,
            "clamped up"
        );
        assert_eq!(
            name_column([&"x".repeat(80)].into_iter()),
            MAX_NAME_COL,
            "clamped down"
        );
    }

    #[test]
    fn scroll_top_follows_selection() {
        assert_eq!(scroll_top(0, 0, 10), 0);
        assert_eq!(scroll_top(15, 0, 10), 6);
        assert_eq!(scroll_top(3, 6, 10), 3);
        assert_eq!(scroll_top(7, 0, 10), 0);
        assert_eq!(scroll_top(5, 0, 0), 0);
    }

    #[test]
    fn scroll_by_clamps_to_content() {
        // 100 lines in a 22-row window => 20 visible, max scroll 80.
        assert_eq!(scroll_by(0, Key::Char('k'), 100, 22), 0);
        assert_eq!(scroll_by(0, Key::Char('j'), 100, 22), 1);
        assert_eq!(scroll_by(0, Key::Char(' '), 100, 22), 20);
        assert_eq!(scroll_by(0, Key::End, 100, 22), 80);
        assert_eq!(scroll_by(75, Key::Char(' '), 100, 22), 80);
        // Content shorter than the window never scrolls.
        assert_eq!(scroll_by(0, Key::End, 5, 22), 0);
    }

    #[test]
    fn step_clamps_to_last_index() {
        assert_eq!(step(0, 1, 3), 1);
        assert_eq!(step(2, 1, 3), 2);
        assert_eq!(step(0, 99, 3), 2);
        assert_eq!(step(0, 1, 0), 0);
    }

    #[test]
    fn diff_headers_beat_add_remove_markers() {
        assert_eq!(diff_style("+++ b/x"), Style::bold());
        assert_eq!(diff_style("--- a/x"), Style::bold());
        assert_eq!(diff_style("+added"), Style::fg(GREEN));
        assert_eq!(diff_style("-removed"), Style::fg(RED));
        assert_eq!(diff_style("@@ -1,2 +1,3 @@"), Style::fg(CYAN));
        assert_eq!(diff_style(" context"), Style::PLAIN);
    }

    /// Both counted columns are sized to the view, so ONE branch's wide numbers
    /// must not shift that branch's row alone. Asserted where it is visible —
    /// every drawn name starting in the same place — because a width computed
    /// and then not used by the row format looks right in a unit test.
    #[test]
    fn a_branch_far_ahead_does_not_shift_its_own_row() {
        let mut app = App::new(
            Git::new(PathBuf::from("/nonexistent")).unwrap(),
            "main".to_string(),
        );
        app.branches = [(3u32, 8u32), (100, 1000), (0, 4)]
            .into_iter()
            .enumerate()
            .map(|(i, counts)| Branch {
                refname: format!("origin/b{i}"),
                commit: "1".repeat(40),
                committed_unix: 1_700_000_000,
                author: "a".to_string(),
                subject: "s".to_string(),
                counts: Some(counts),
            })
            .collect();
        app.readiness = vec![
            record::Readiness::Ready,
            record::Readiness::Missing {
                missing: 10,
                total: 100,
            },
            record::Readiness::Empty,
        ];
        app.prospects = vec![git::Prospect::Outstanding; 3];
        app.now = 1_700_000_600;
        app.apply_filter();

        let frame = app.render(24, 100).text();
        let offsets: Vec<usize> = frame.lines().filter_map(|l| l.find("origin/b")).collect();
        assert_eq!(offsets.len(), 3, "all three rows drawn");
        assert!(
            offsets.windows(2).all(|w| w.first() == w.last()),
            "a wide cell shifted its own row: {offsets:?}"
        );
    }

    /// The one mechanical risk in reading a verdict by POSITION: `cells` is
    /// indexed by the VIEW index, and the draw loop enumerates before it skips,
    /// so a scrolled row must still be handed its own branch's cell. Nothing
    /// else in this suite scrolls a list — every other frame test fits on one
    /// screen — so an off-by-`top` would draw every visible row with a verdict
    /// belonging to a branch further up, and nothing would say so.
    #[test]
    fn a_scrolled_row_shows_its_own_branch_verdict() {
        // No repo is touched: the render path asks git nothing.
        let mut app = App::new(
            Git::new(PathBuf::from("/nonexistent")).unwrap(),
            "main".to_string(),
        );
        app.branches = (0..40)
            .map(|i| Branch {
                refname: format!("origin/b{i:02}"),
                commit: "1".repeat(40),
                committed_unix: 1_700_000_000,
                author: "a".to_string(),
                subject: "s".to_string(),
                // Counts unique to each branch, for the verdict's reason below
                // and now load-bearing in the same way: the A/B cell became a
                // lookup BY POSITION with this change, where it used to be
                // recomputed from the row's own branch, and forty identical
                // cells cannot tell a mispaired one from a right one.
                counts: Some((i, 0)),
            })
            .collect();
        // A verdict unique to each branch, so a row pairing the two wrongly
        // cannot look right.
        app.readiness = (0..40)
            .map(|missing| record::Readiness::Missing { missing, total: 40 })
            .collect();
        app.prospects = vec![git::Prospect::Outstanding; 40];
        app.now = 1_700_000_600;
        app.apply_filter();

        for sel in [0usize, 10, 25, 39] {
            app.sel = sel;
            let frame = app.render(24, 100).text();
            let mut rows = 0usize;
            for line in frame.lines() {
                let Some(at) = line.find("origin/b") else {
                    continue;
                };
                let n: usize = match line
                    .get(at.saturating_add(8)..at.saturating_add(10))
                    .and_then(|d| d.parse().ok())
                {
                    Some(n) => n,
                    None => continue,
                };
                rows = rows.saturating_add(1);
                // Leading space so `4/40!` cannot match inside `14/40!`.
                assert!(
                    line.contains(&format!(" {n}/40!")),
                    "origin/b{n:02} carries another branch's verdict at sel={sel}: {line}"
                );
                // Bounded on BOTH sides: `4/0` sits inside `14/0` at the left,
                // and the cell is padded to the column width at the right.
                assert!(
                    line.contains(&format!(" {n}/0 ")),
                    "origin/b{n:02} carries another branch's counts at sel={sel}: {line}"
                );
            }
            assert!(rows > 1, "nothing was drawn to check at sel={sel}");
        }
    }

    fn listed_app(n: u32) -> App {
        let mut app = App::new(
            Git::new(PathBuf::from("/nonexistent")).unwrap(),
            "main".to_string(),
        );
        app.branches = (0..n)
            .map(|i| Branch {
                refname: format!("origin/b{i:02}"),
                commit: "1".repeat(40),
                committed_unix: 1_700_000_000,
                author: "a".to_string(),
                subject: "s".to_string(),
                counts: Some((1, 0)),
            })
            .collect();
        app.readiness = (0..n).map(|_| record::Readiness::Ready).collect();
        app.prospects = vec![git::Prospect::Outstanding; n as usize];
        app.apply_filter();
        app
    }

    /// The rows a frame shows, by the branch each names: what a press is read
    /// against.
    fn picks(frame: &Frame) -> Vec<(usize, String)> {
        (0..frame.rows)
            .filter_map(|row| frame.picked(row).map(|r| (row, r.to_string())))
            .collect()
    }

    /// The frame names the branch drawn on each of its rows — below the title,
    /// the stale-base banner when it shows and the header, from the row the
    /// list is scrolled to — and on no other row.
    #[test]
    fn the_frame_names_the_branch_on_each_row() {
        let mut app = listed_app(40);
        // 24 rows: title, header, 21 branches, status.
        let frame = app.render(24, 100);
        let rows = picks(&frame);
        assert_eq!(rows.len(), 21);
        assert_eq!(rows.first(), Some(&(2, "origin/b00".to_string())));
        assert_eq!(rows.last(), Some(&(22, "origin/b20".to_string())));
        app.sel = 30;
        let frame = app.render(24, 100);
        let text = frame.text();
        for (row, name) in picks(&frame) {
            let drawn = text.lines().nth(row).unwrap_or_default();
            assert!(drawn.contains(&name), "{name} is not on row {row}: {drawn}");
        }
        app.base_stale = Some(("origin/main".to_string(), 1));
        assert_eq!(
            picks(&app.render(24, 100)).first().map(|(row, _)| *row),
            Some(3)
        );
        // A frame with no room for a branch names none.
        assert!(picks(&app.render(4, 100)).is_empty());
    }

    /// A press selects the branch it named, wherever the list has moved it
    /// since, and a branch no longer listed is nothing.
    #[test]
    fn a_press_selects_the_branch_it_named() {
        let mut app = listed_app(40);
        app.pick("origin/b07", false, 24).unwrap();
        assert_eq!(app.sel, 7);
        app.filter = "b3".to_string();
        app.apply_filter();
        app.pick("origin/b35", false, 24).unwrap();
        let name = app
            .view
            .get(app.sel)
            .and_then(|&i| app.branches.get(i))
            .map(|b| b.refname.clone());
        assert_eq!(name.as_deref(), Some("origin/b35"));
        let sel = app.sel;
        app.pick("origin/b07", false, 24).unwrap();
        assert_eq!(app.sel, sel, "filtered out: nothing");
    }

    /// A press answers no prompt and selects nothing under one, nothing off
    /// the list takes a press at all, and one made under the filter's bar ends
    /// the editing, so the keys after it are the list's.
    #[test]
    fn a_press_answers_no_prompt_and_ends_the_filter() {
        let mut app = listed_app(5);
        app.prompt = Some(Prompt::Sweep { paths: Vec::new() });
        app.pick("origin/b03", true, 24).unwrap();
        assert_eq!(app.sel, 0);
        assert!(app.prompt.is_some());
        app.prompt = None;
        app.screen = Screen::Log;
        app.pick("origin/b03", true, 24).unwrap();
        assert_eq!(app.sel, 0);
        assert!(matches!(app.screen, Screen::Log));
        app.screen = Screen::List;
        app.editing_filter = true;
        app.pick("origin/b03", false, 24).unwrap();
        assert_eq!(app.sel, 3);
        assert!(!app.editing_filter);
        assert!(app.stale_typeahead());
    }

    /// The wheel moves the list's selection and scrolls the log, within their
    /// ends — wrapped rows counted — and over the squash confirmation it does
    /// nothing: any key but `y` there is a no, and a wheel is not a key. The
    /// review's pane is the window's to scroll.
    #[test]
    fn the_wheel_scrolls_and_answers_nothing() {
        let mut app = listed_app(40);
        app.wheel(3, 24, 80);
        assert_eq!(app.sel, 3);
        app.wheel(-10, 24, 80);
        assert_eq!(app.sel, 0);
        app.wheel(100, 24, 80);
        assert_eq!(app.sel, 39);

        app.screen = Screen::Log;
        app.log = (0..30).map(|i| Line::plain(format!("{i}"))).collect();
        app.wheel(5, 24, 80);
        assert_eq!(app.log_scroll, 5);
        app.wheel(50, 24, 80);
        assert_eq!(app.log_scroll, 30 - 22);
        app.log.push(Line::plain("x".repeat(200)));
        app.wheel(50, 24, 80);
        assert_eq!(app.log_scroll, 31 + 2 - 22, "a long line is three rows");

        app.screen = Screen::Review;
        app.prompt = Some(Prompt::Squash);
        app.wheel(4, 24, 80);
        assert!(matches!(app.prompt, Some(Prompt::Squash)));
    }

    #[test]
    #[ignore = "uses git"]
    fn file_review_uses_the_original_patch_even_after_the_ref_moves() {
        let (_root, work) = repo("file-review");
        git_in(
            &work,
            &["checkout", "-b", "add-files", "origin/work-0001-feature"],
        );
        std::fs::write(
            work.join("a file.rs"),
            "line\n".repeat(2000) + "last line\n",
        )
        .unwrap();
        std::fs::write(work.join("binary"), [0, 255, 0]).unwrap();
        git_in(&work, &["add", "."]);
        git_in(
            &work,
            &["commit", "-m", "example\n\ndiff --git a/fake b/fake"],
        );
        git_in(&work, &["push", "origin", "HEAD:work-0001-feature"]);
        git_in(&work, &["checkout", "main"]);
        let mut app = app_on(&work);
        let mut ui = FakeUi::new();
        app.pick("origin/work-0001-feature", true, 24).unwrap();
        let all = app.render(24, 120);
        let whole = &all.shows().unwrap().document.text;
        assert!(whole.contains("diff --git a/fake b/fake"));
        let tip = git_in(&work, &["rev-parse", "main"]);
        git_in(
            &work,
            &[
                "update-ref",
                "refs/remotes/origin/work-0001-feature",
                "main",
            ],
        );
        app.pick(all.picked(0).unwrap(), false, 24).unwrap();
        let picker = app.render(24, 120);
        assert!(picker.shows().is_none());
        assert!(picker.text().contains("Changed files (3)"));
        assert!(picker.text().contains("+2001"));
        assert!(picker.text().contains("a file.rs"));
        app.handle(Key::Down, &mut ui).unwrap();
        app.handle(Key::Enter, &mut ui).unwrap();
        let mut chunks = Vec::new();
        for i in 1..=3 {
            let frame = app.render(24, 120);
            assert!(frame.text().contains(&format!("{i}/3")));
            let pane = frame.shows().unwrap();
            assert!(Arc::ptr_eq(&pane.document, &all.shows().unwrap().document));
            chunks.push(&whole[pane.range.clone()]);
            app.handle(Key::Char(']'), &mut ui).unwrap();
        }
        assert!(chunks[0].ends_with("+last line"));
        assert!(chunks[1].contains("Binary files"));
        assert_eq!(chunks.join("\n"), whole.split_once("\ndiff\n").unwrap().1);
        for key in [Key::Char('r'), Key::Char('s')] {
            app.handle(key, &mut ui).unwrap();
            assert!(app.prompt.is_none());
            assert!(app.render(24, 120).text().contains("All files to land"));
        }
        app.handle(Key::Char('['), &mut ui).unwrap();
        assert!(app.render(24, 120).text().contains("2/3"));
        app.handle(Key::Esc, &mut ui).unwrap();
        app.pick(picker.picked(1).unwrap(), false, 24).unwrap();
        assert!(app.stale_typeahead());
        assert_eq!(app.render(24, 120).shows().unwrap().range, 0..whole.len());
        assert_eq!(git_in(&work, &["rev-parse", "main"]), tip);
    }

    #[test]
    fn file_picker_scrolls_and_rejects_a_stale_row() {
        let mut app = reviewing_fixture();
        let mut ui = FakeUi::new();
        let review = app.reviewing.as_mut().unwrap();
        let lines: Vec<_> = (0..40)
            .map(|n| Line::plain(format!("diff --git a/{n} b/{n}")))
            .collect();
        review.document = Arc::new(Document::new(8, &lines));
        review.files =
            files::Files::index(&review.document, lines.len(), app.git.admission()).unwrap();
        app.handle(Key::Char('f'), &mut ui).unwrap();
        app.wheel(100, 6, 90);
        let picker = app.render(6, 90);
        assert_eq!(picker.scroll().unwrap().first, 37);
        for key in [Key::Char('r'), Key::Char('s')] {
            app.handle(key, &mut ui).unwrap();
            assert!(app.prompt.is_none());
            assert!(app.render(6, 90).text().contains("All files to land"));
        }
        app.stale_typeahead = true;
        app.pick(":files:7:40", false, 6).unwrap();
        assert!(app.stale_typeahead());
        assert!(app.render(6, 90).text().contains("All files to land"));
        app.settle_prompt(&mut ui).unwrap();
        assert!(app.render(6, 90).shows().is_none());
        app.pick(picker.picked(4).unwrap(), false, 6).unwrap();
        assert!(app.render(6, 90).text().contains("40/40"));
        app.handle(Key::Char('h'), &mut ui).unwrap();
        assert!(app.render(6, 90).text().contains("Changed files"));
        app.handle(Key::Up, &mut ui).unwrap();
        app.handle(Key::Char('l'), &mut ui).unwrap();
        assert!(app.render(6, 90).text().contains("39/40"));
        app.feed(vec![Key::Char('a'), Key::Char('r')], &mut ui)
            .unwrap();
        assert!(app.stale_typeahead());
        assert!(app.render(6, 90).text().contains("All files"));
    }

    /// The review hands the window's pane the preview whole, a long line
    /// unclipped and each diff line with its style, between the title and the
    /// footer, and the reading keys only while no prompt is up to take them.
    /// The same review keeps its document, so the pane keeps its place and
    /// selection across frames.
    #[test]
    fn the_review_hands_the_pane_the_whole_preview() {
        let mut app = reviewing_fixture();
        let long = format!("+{}END", "x".repeat(150));
        let lines = [
            Line::plain("head"),
            Line::new(long.clone(), diff_style("+")),
        ];
        if let Some(r) = app.reviewing.as_mut() {
            r.document = Arc::new(Document::new(7, &lines));
        }
        let frame = app.render(10, 60);
        let pane = frame.shows().expect("the review shows a pane");
        assert_eq!((pane.row, pane.rows), (1, 8), "between title and footer");
        assert!(pane.keys);
        assert_eq!(pane.document.text, format!("head\n{long}"));
        assert_eq!(
            pane.document.styles,
            vec![(5..5 + long.len(), Style::fg(GREEN))]
        );
        assert!(Arc::ptr_eq(
            &pane.document,
            &app.render(10, 60).shows().unwrap().document
        ));
        app.prompt = Some(Prompt::Squash);
        assert!(!app.render(10, 60).shows().unwrap().keys);
    }

    /// A document is the lines joined, hostile scalars replaced as a row
    /// replaces them but tabs kept for the pane to lay out and a copy to
    /// carry, and only styled, non-empty lines carry a range.
    #[test]
    fn a_document_keeps_tabs_and_scrubs_the_rest() {
        let doc = Document::new(
            1,
            &[
                Line::new("+a\tb\u{1b}[31m", diff_style("+")),
                Line::new("", Style::fg(RED)),
                Line::plain("\u{202e}x"),
            ],
        );
        assert_eq!(doc.text, "+a\tb\u{b7}[31m\n\n\u{b7}x");
        let marked = Document::new(2, &[Line::new("\u{feff}+x", Style::fg(GREEN))]);
        assert_eq!(marked.text, "\u{b7}+x");
        assert_eq!(doc.styles, vec![(0..10, Style::fg(GREEN))]);
    }

    /// What the list reports for one branch: what a landing would find there.
    fn prospect_of(app: &App, name: &str) -> Option<git::Prospect> {
        app.branches
            .iter()
            .position(|b| b.refname == name)
            .and_then(|i| app.prospects.get(i).copied())
    }

    /// The query half, over a real repo in the state that produced the report:
    /// a branch landed by REPLAY, so the base carries its patches under new oids
    /// while the remote still carries the originals.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_branch_landed_under_new_oids_is_read_as_having_nothing_to_land() {
        // No "landed" in the tag: the title bar carries this path, and the frame
        // assertion below counts the word.
        let (root, work) = repo("replayed-oids");
        // A second branch, genuinely outstanding, to hold the first to a
        // DIFFERENCE rather than to a constant.
        git_in(&work, &["checkout", "-b", "work-0002-open"]);
        std::fs::write(work.join("g"), "g\n").unwrap();
        git_in(&work, &["add", "g"]);
        git_in(&work, &["commit", "-m", "open: step"]);
        git_in(&work, &["push", "origin", "work-0002-open"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0002-open"]);
        // Land the first the way `r` does. The base moves on FIRST, so the
        // replay rewrites the oid instead of fast-forwarding onto it — without
        // that commit the cherry-pick keeps the oid and there is nothing to see.
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0001-feature"]);

        let app = app_on(&work);
        assert_eq!(
            prospect_of(&app, "origin/work-0001-feature"),
            Some(git::Prospect::Nothing),
            "its patch is on main"
        );
        assert_eq!(
            prospect_of(&app, "origin/work-0002-open"),
            Some(git::Prospect::Outstanding),
            "still outstanding"
        );
        // Ancestry still counts the landed branch a commit ahead — the number
        // the QUERY reports, and the reason it could not be the answer.
        let counts = app
            .branches
            .iter()
            .find(|b| b.refname == "origin/work-0001-feature")
            .and_then(|b| b.counts);
        assert_eq!(counts, Some((1, 2)), "ahead by ancestry, carried by main");

        let mut ui = FakeUi::new();
        app.redraw(&mut ui).unwrap();
        assert_eq!(ui.last().matches("landed").count(), 1, "{}", ui.last());
        // And the DRAWN row does not repeat that ancestry count beside the word
        // for having nothing to land — the two cells describe one branch.
        let row = ui
            .last()
            .lines()
            .find(|l| l.contains("origin/work-0001-feature"))
            .unwrap_or_default()
            .to_string();
        // Bounded, or a fixture that grew to `10/2` would satisfy `0/2` while
        // showing the very ancestry count this is about.
        assert!(row.contains(" 0/2 "), "a landed row takes nothing: {row}");
        assert!(
            !row.contains(" 1/2 "),
            "the ancestry count must not stand: {row}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A SQUASH landing carries a branch's commits as ONE, so not one of their
    /// patch ids has a match on the base: a replay selection calls every one of
    /// them outstanding, on a branch whose diffstat against the base is empty
    /// and which `r` refuses. Asking the TREE is what covers both landing modes
    /// with one question.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_branch_landed_as_one_squash_commit_is_read_the_same_way() {
        let (root, work) = repo("squashed-flat");
        // Two commits, so the squash really is a different shape from the branch.
        git_in(
            &work,
            &[
                "checkout",
                "-b",
                "work-0003-two",
                "origin/work-0001-feature",
            ],
        );
        std::fs::write(work.join("g"), "g\n").unwrap();
        git_in(&work, &["add", "g"]);
        git_in(&work, &["commit", "-m", "second step"]);
        git_in(&work, &["push", "origin", "work-0003-two"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0003-two"]);
        git_in(&work, &["merge", "--squash", "origin/work-0003-two"]);
        git_in(&work, &["commit", "-m", "squash-landed"]);

        let app = app_on(&work);
        assert_eq!(
            prospect_of(&app, "origin/work-0003-two"),
            Some(git::Prospect::Nothing),
            "the base carries its tree"
        );
        // The check this replaced, run over the same repo: a replay selection
        // sees two outstanding commits here, which is what put `ok` on the row.
        let picks = app
            .git
            .run_ok(&[
                "rev-list",
                "--count",
                "--no-merges",
                "--cherry-pick",
                "--right-only",
                "refs/heads/main...refs/remotes/origin/work-0003-two",
                "--",
            ])
            .unwrap();
        assert_eq!(picks.trim(), "2", "patch ids cannot see a squash");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Every ORDINARY commit landed and the merge joining them carrying content
    /// of its own — the shape a conflict resolution takes. A replay selection
    /// has to skip merges to say anything at all, so it reports nothing
    /// outstanding and would dim a branch whose work is still only on the branch.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_merge_carrying_its_own_content_is_not_read_as_landed() {
        let (root, work) = repo("evil-merge");
        git_in(&work, &["checkout", "-b", "side", "main"]);
        std::fs::write(work.join("h"), "h\n").unwrap();
        git_in(&work, &["add", "h"]);
        git_in(&work, &["commit", "-m", "side: step"]);
        // A merge that adds a file NEITHER parent has.
        git_in(
            &work,
            &[
                "checkout",
                "-b",
                "work-0004-merged",
                "origin/work-0001-feature",
            ],
        );
        git_in(&work, &["merge", "--no-commit", "--no-ff", "side"]);
        std::fs::write(work.join("evil"), "resolved\n").unwrap();
        git_in(&work, &["add", "evil"]);
        git_in(&work, &["commit", "-m", "merge side, resolved"]);
        git_in(&work, &["push", "origin", "work-0004-merged"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0004-merged"]);
        // Both ordinary commits land by patch; the merge's own content does not.
        git_in(&work, &["cherry-pick", "origin/work-0001-feature"]);
        git_in(&work, &["cherry-pick", "side"]);

        let app = app_on(&work);
        assert_eq!(
            prospect_of(&app, "origin/work-0004-merged"),
            Some(git::Prospect::Outstanding),
            "the merge's own content is on no commit main has"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The reported row, rebuilt. A branch landed by replay whose base then
    /// moved onto the SAME LINES: its patches are upstream, and the tip they
    /// sit on no longer merges — so the tree question that answers `landed` for
    /// every quieter version of this cannot answer at all, and the row went
    /// back to reading `ok`, an invitation to a landing `r` refuses outright.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_landed_branch_the_base_has_moved_past_still_reads_landed() {
        // No "landed" in the tag: the title bar carries this path, and the
        // frame assertion below counts the word.
        let (root, work) = repo("replayed-then-conflicting");
        // Landed the way `r` lands: the base moves first, so the replay rewrites
        // the oid rather than fast-forwarding onto it.
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0001-feature"]);
        // And then past it, on the one line the branch also changed.
        std::fs::write(work.join("f"), "three\n").unwrap();
        git_in(&work, &["commit", "-am", "main: the same line again"]);

        let git = Git::discover(&work).unwrap();
        // The merge really is unanswerable here, so nothing below can pass for
        // the reason the quieter tests pass.
        assert!(
            matches!(
                git.merge_tree(
                    &git.rev_parse("refs/heads/main").unwrap(),
                    "refs/remotes/origin/work-0001-feature"
                ),
                Ok(git::MergeResult::Conflicted)
            ),
            "the base has to have moved onto the branch's own lines"
        );

        let mut app = app_on(&work);
        assert_eq!(
            prospect_of(&app, "origin/work-0001-feature"),
            Some(git::Prospect::Nothing),
            "every commit it carries is already on main by patch"
        );
        let mut ui = FakeUi::new();
        app.redraw(&mut ui).unwrap();
        assert_eq!(ui.last().matches("landed").count(), 1, "{}", ui.last());

        // What the cell was inviting: `r` on this row lands nothing and says so,
        // which is the disagreement the row must not have advertised.
        let before = git_in(&work, &["rev-parse", "main"]).trim().to_string();
        app.handle(Key::Enter, &mut ui).unwrap();
        app.handle(Key::Char('r'), &mut ui).unwrap();
        assert_eq!(
            git_in(&work, &["rev-parse", "main"]).trim(),
            before,
            "nothing may land"
        );
        app.redraw(&mut ui).unwrap();
        assert!(
            ui.last().contains("does not merge cleanly"),
            "{}",
            ui.last()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The other half of the conflicted arm, on one repo so each branch is held
    /// to a DIFFERENCE rather than to a constant: two branches that both fail to
    /// merge, one carrying nothing main lacks and one carrying work that has
    /// never landed. Reading them the same way is what the old answer did.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_conflicting_branch_with_work_left_is_not_read_as_landed() {
        let (root, work) = repo("conflicting-open");
        // Branched before main moves, and changing the same line, so this one
        // conflicts too — the two rows differ only in what they still carry.
        git_in(&work, &["checkout", "-b", "work-0002-open"]);
        std::fs::write(work.join("f"), "open\n").unwrap();
        // With a COMPLETE record, because `ok` is the only cell `!merge`
        // replaces — the reported row had one, and without it this branch would
        // read as owing reviews and never reach the new word.
        git_in(
            &work,
            &["commit", "-am", &format!("open: step\n\n{RECORD}")],
        );
        git_in(&work, &["push", "origin", "work-0002-open"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0002-open"]);
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0001-feature"]);
        std::fs::write(work.join("f"), "three\n").unwrap();
        git_in(&work, &["commit", "-am", "main: the same line again"]);

        let app = app_on(&work);
        assert_eq!(
            prospect_of(&app, "origin/work-0001-feature"),
            Some(git::Prospect::Nothing),
            "landed, and the conflict is only the base having moved past it"
        );
        assert_eq!(
            prospect_of(&app, "origin/work-0002-open"),
            Some(git::Prospect::Conflicted),
            "its one commit is on no commit main has"
        );
        let mut ui = FakeUi::new();
        app.redraw(&mut ui).unwrap();
        assert_eq!(ui.last().matches("landed").count(), 1, "{}", ui.last());
        assert_eq!(ui.last().matches("!merge").count(), 1, "{}", ui.last());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Why the patch count behind a conflicted merge does NOT exclude merges,
    /// unlike the selection `land.rs` replays: a merge commit carrying content
    /// of its own has no patch id that a base could match, so skipping it would
    /// count a branch whose work exists nowhere else as fully landed — the one
    /// direction this answer must never be wrong in.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_conflicting_branch_whose_merge_carries_content_is_not_read_as_landed() {
        let (root, work) = repo("conflicting-evil-merge");
        git_in(&work, &["checkout", "-b", "side", "main"]);
        std::fs::write(work.join("h"), "h\n").unwrap();
        git_in(&work, &["add", "h"]);
        git_in(&work, &["commit", "-m", "side: step"]);
        git_in(
            &work,
            &[
                "checkout",
                "-b",
                "work-0004-merged",
                "origin/work-0001-feature",
            ],
        );
        git_in(&work, &["merge", "--no-commit", "--no-ff", "side"]);
        std::fs::write(work.join("evil"), "resolved\n").unwrap();
        git_in(&work, &["add", "evil"]);
        git_in(&work, &["commit", "-m", "merge side, resolved"]);
        git_in(&work, &["push", "origin", "work-0004-merged"]);
        git_in(&work, &["checkout", "main"]);
        git_in(&work, &["branch", "-D", "work-0004-merged"]);
        // Both ordinary commits land by patch, and then main moves onto the line
        // one of them touched, so the merge cannot answer for the branch either.
        // The empty commit first, or the replay keeps the branch's own oids and
        // the merge base is the branch itself — a clean merge, and no conflict
        // to reach the count this test is about.
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0001-feature"]);
        git_in(&work, &["cherry-pick", "side"]);
        std::fs::write(work.join("f"), "three\n").unwrap();
        git_in(&work, &["commit", "-am", "main: the same line again"]);

        let app = app_on(&work);
        assert_eq!(
            prospect_of(&app, "origin/work-0004-merged"),
            Some(git::Prospect::Conflicted),
            "the merge's own content is on no commit main has"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The unanswerable half, at the layer that decides it, over BOTH arms that
    /// reach it — they are different git outcomes and only one of them is a
    /// conflict. A ref that does not resolve exits 1, which `merge_tree` reads
    /// as `Conflicted`; unrelated histories exit 128 and are `Unavailable`.
    /// Neither may answer "nothing to land", where a wrong `landed` would hide
    /// a branch worth opening — and a branch sharing NO history may not answer
    /// `ok` either, since `preview` and both landing modes stop without a merge
    /// base, so that row cannot even be opened.
    #[test]
    #[ignore = "drives a real git repo; the sandbox gate has no git, the host preflight does"]
    fn a_merge_git_cannot_compute_is_not_reported_as_landed() {
        let (root, work) = repo("unanswerable");
        // A second root, so one branch shares no history with the base at all.
        git_in(&work, &["checkout", "--orphan", "alien"]);
        git_in(&work, &["rm", "-rf", "."]);
        std::fs::write(work.join("a"), "alien\n").unwrap();
        git_in(&work, &["add", "a"]);
        git_in(&work, &["commit", "-m", "alien root"]);
        git_in(&work, &["push", "origin", "alien"]);
        git_in(&work, &["checkout", "-f", "main"]);
        git_in(&work, &["branch", "-D", "alien"]);
        // Land the real branch, so the answerable question here answers YES and
        // the unanswerable one is held to a difference rather than a constant.
        git_in(&work, &["commit", "--allow-empty", "-m", "main moves on"]);
        git_in(&work, &["cherry-pick", "origin/work-0001-feature"]);
        let git = Git::discover(&work).unwrap();
        let base_oid = git.base_oid("main").unwrap();
        let base = git.base_tree(&base_oid).unwrap();
        assert_eq!(
            git.prospect(&base, "refs/remotes/origin/work-0001-feature")
                .ok(),
            Some(git::Prospect::Nothing),
            "main carries its tree"
        );
        // The patch count behind the conflicted arm cannot answer for a ref
        // that does not resolve either, and an unreadable count must not become
        // an answer of nothing.
        assert_eq!(
            git.prospect(&base, "refs/remotes/origin/no-such-branch")
                .ok(),
            Some(git::Prospect::Conflicted),
            "a ref that does not resolve is not an answer of nothing to land"
        );
        assert_eq!(
            git.prospect(&base, "refs/remotes/origin/alien").ok(),
            Some(git::Prospect::Conflicted),
            "a branch with no merge base is one no landing can take"
        );
        // The claim above rests on that: `preview` asks for a merge base before
        // anything else, so the row `ok` would have invited cannot be opened.
        assert!(
            land::preview(&git, "main", "origin/alien").is_err(),
            "an alien branch must be unopenable, or `ok` was not the wrong cell"
        );
        // The two really are distinct outcomes, so this test covers two arms
        // rather than one twice.
        assert!(
            matches!(
                git.merge_tree(
                    &git.rev_parse("refs/heads/main").unwrap(),
                    "refs/remotes/origin/alien"
                ),
                Ok(git::MergeResult::Unavailable(_))
            ),
            "unrelated histories are refused, not merged with conflicts"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn listed(counts: Option<(u32, u32)>) -> Branch {
        Branch {
            refname: "origin/td-sh-rolling".to_string(),
            commit: "1111111111111111111111111111111111111111".to_string(),
            committed_unix: 1_700_000_000,
            author: "a".to_string(),
            subject: "s".to_string(),
            counts,
        }
    }

    /// The row this whole change exists for. A landing rewrites the oids, so the
    /// branch's own copies sit on the remote until its agent rebases, and
    /// `%(ahead-behind:)` — pure ancestry — goes on counting them: `3/8 ok`, on a
    /// branch whose whole tree main already carries and which `r` would refuse
    /// with "nothing to replay". `ok` is the cell that reads as an invitation.
    #[test]
    fn a_branch_the_base_already_carries_reads_landed_not_ok() {
        let b = listed(Some((3, 8)));
        // A COMPLETE record: what made the row read as three commits waiting.
        assert_eq!(
            ready_cell(&b, Some(&record::Readiness::Ready), git::Prospect::Nothing),
            ("landed".to_string(), true)
        );
        // The same branch with its patches genuinely outstanding is untouched —
        // the record is the answer while there is still something to land.
        assert_eq!(
            ready_cell(
                &b,
                Some(&record::Readiness::Ready),
                git::Prospect::Outstanding
            ),
            ("ok".to_string(), false)
        );
    }

    /// A branch that does not merge cannot be landed by either key, so `ok` is
    /// as much an invitation there as it is on a landed one — but only `ok` is
    /// replaced. A record that already complains keeps its own words: it says
    /// how many commits are missing one, which no conflict can report, and it
    /// reads as "not ready" either way.
    #[test]
    fn a_branch_that_does_not_merge_does_not_read_ok() {
        let b = listed(Some((2, 18)));
        assert_eq!(
            ready_cell(
                &b,
                Some(&record::Readiness::Ready),
                git::Prospect::Conflicted
            ),
            ("!merge".to_string(), false),
            "not dimmed: there is something here, and it needs a rebase"
        );
        for verdict in [
            record::Readiness::Missing {
                missing: 1,
                total: 2,
            },
            record::Readiness::Unknown,
        ] {
            assert_eq!(
                ready_cell(&b, Some(&verdict), git::Prospect::Conflicted),
                (verdict.label(), false),
                "a record that already complains is the more specific answer"
            );
        }
        // No record read at all is the same rule one step further: `?` already
        // says "open this", so the conflict does not need the cell.
        assert_eq!(
            ready_cell(&b, None, git::Prospect::Conflicted),
            ("?".to_string(), false),
            "an unread record is not replaced either"
        );
    }

    /// Landed is not the pre-existing empty: `-` is a branch with no commits at
    /// all over the base, and both dim. The A/B column used to be what told
    /// them apart, and since the ahead half became what a LANDING would take it
    /// reads `0` for both — so the WORD is now the only thing that does, which
    /// makes not sharing it load-bearing rather than tidy.
    #[test]
    fn an_empty_branch_and_a_landed_one_are_not_spelt_the_same() {
        let empty = listed(Some((0, 4)));
        let landed = listed(Some((3, 8)));
        assert_eq!(
            ready_cell(
                &empty,
                Some(&record::Readiness::Empty),
                git::Prospect::Outstanding
            ),
            ("-".to_string(), true)
        );
        assert_eq!(
            ready_cell(
                &landed,
                Some(&record::Readiness::Ready),
                git::Prospect::Nothing
            ),
            ("landed".to_string(), true)
        );
        assert_eq!(counts_cell(&empty, git::Prospect::Outstanding), "0/4");
        assert_eq!(counts_cell(&landed, git::Prospect::Nothing), "0/8");
    }

    /// The ahead half is the landing's, the behind half is ancestry's, and only
    /// a count a query PROVED is zero is replaced — an outstanding branch keeps
    /// the number `%(ahead-behind:)` gave, conflicted or not.
    #[test]
    fn the_ahead_count_is_what_a_landing_would_take() {
        let b = listed(Some((10, 34)));
        assert_eq!(
            counts_cell(&b, git::Prospect::Nothing),
            "0/34",
            "landed takes nothing"
        );
        assert_eq!(counts_cell(&b, git::Prospect::Outstanding), "10/34");
        assert_eq!(
            counts_cell(&b, git::Prospect::Conflicted),
            "10/34",
            "a branch that will not merge still has its commits to answer for"
        );
        // Pre-2.41 git reports no counts, and the landing's half is knowable
        // without them: `?/?` was never wrong, but `0/?` is more.
        assert_eq!(counts_cell(&listed(None), git::Prospect::Nothing), "0/?");
        assert_eq!(
            counts_cell(&listed(None), git::Prospect::Outstanding),
            "?/?"
        );
    }

    /// Where git reports no ahead-behind counts (pre-2.41), the tree question is
    /// asked of every branch — and an ANCESTOR of the base answers yes to it,
    /// having nothing over the base to have landed. `-` is the honest cell
    /// there, and it must win over the one the query offers.
    #[test]
    fn a_branch_with_no_commits_says_so_rather_than_claiming_it_landed() {
        assert_eq!(
            ready_cell(
                &listed(None),
                Some(&record::Readiness::Empty),
                git::Prospect::Nothing
            ),
            ("-".to_string(), true),
            "no commits over the base is not a landing"
        );
    }

    /// A record that could not be read shows `?` and is NOT dimmed: an
    /// unreadable branch is the one most worth opening, and dim is this list's
    /// word for the opposite.
    #[test]
    fn an_unreadable_record_shows_a_question_mark_and_is_not_dimmed() {
        assert_eq!(
            ready_cell(
                &listed(Some((3, 8))),
                Some(&record::Readiness::Unknown),
                git::Prospect::Outstanding
            ),
            ("?".to_string(), false)
        );
        assert_eq!(
            ready_cell(&listed(None), None, git::Prospect::Outstanding),
            ("?".to_string(), false)
        );
    }

    /// The column is sized to its verdicts rather than the verdicts to the
    /// column. `Missing` carries the branch's ahead count, which is unbounded,
    /// so `10/100!` is a real verdict and a fixed six shifts BRANCH and SUBJECT
    /// right on that row alone. Clipping is not the alternative: `10/100!` cut
    /// to six is `10/100`, a verdict that reads as agreement.
    #[test]
    fn the_ready_column_grows_to_the_verdict_it_has_to_show() {
        let b = listed(Some((3, 8)));
        let verdicts = [
            record::Readiness::Ready,
            record::Readiness::Empty,
            record::Readiness::Unknown,
            record::Readiness::Missing {
                missing: 10,
                total: 12,
            },
            record::Readiness::Missing {
                missing: 10,
                total: 100,
            },
        ];
        let mut labels: Vec<String> = verdicts
            .iter()
            .map(|v| ready_cell(&b, Some(v), git::Prospect::Outstanding).0)
            .collect();
        labels.push(ready_cell(&b, None, git::Prospect::Nothing).0);
        labels.push(
            ready_cell(
                &b,
                Some(&record::Readiness::Ready),
                git::Prospect::Conflicted,
            )
            .0,
        );

        let width = fitted(labels.iter().map(String::as_str), READY_COL);
        for label in &labels {
            assert!(
                label.chars().count() <= width,
                "{label} overruns a {width}-wide READY"
            );
        }
        assert_eq!(width, 7, "widened for 10/100!");
        // `fitted` counts CHARS, so a verdict that was not ASCII would be
        // measured narrower than it draws and shift the columns right of it.
        for label in &labels {
            assert!(
                label.is_ascii(),
                "{label} is measured in chars, so it must be ASCII"
            );
        }
        // The floor holds when nothing needs the room, so the common table does
        // not jitter as branches come and go.
        assert_eq!(fitted(["ok", "-"].into_iter(), READY_COL), READY_COL);
        assert_eq!(fitted([].into_iter(), READY_COL), READY_COL);
        assert_eq!(fitted(["landed"].into_iter(), READY_COL), READY_COL);
        assert_eq!(fitted(["!merge"].into_iter(), READY_COL), READY_COL);
    }

    /// A/B is the other unbounded cell and was left fixed at seven while READY
    /// was sized — the same misalignment one column over, and reachable by the
    /// same branch, since `Missing`'s total IS the ahead count: 100 ahead and
    /// 1000 behind is `100/1000`, eight wide.
    #[test]
    fn the_counts_column_grows_with_the_counts() {
        assert_eq!(fitted(["3/8", "0/12"].into_iter(), COUNTS_COL), COUNTS_COL);
        assert_eq!(fitted(["100/1000"].into_iter(), COUNTS_COL), 8);
        assert_eq!(
            fitted(
                [listed(Some((100, 1000))).counts_label().as_str()].into_iter(),
                COUNTS_COL
            ),
            8,
            "the label a branch that far ahead actually renders"
        );
    }

    /// No test can assert a colour is legible, but it can assert the pane never
    /// picks a fixed dark palette slot for text — and that the message the
    /// landing commits with is not the thing de-emphasised.
    #[test]
    fn the_review_pane_de_emphasises_with_dim_not_bright_black() {
        let branch = Branch {
            refname: "origin/work-0001-feature".to_string(),
            commit: "1111111111111111111111111111111111111111".to_string(),
            committed_unix: 1_700_000_000,
            author: "a".to_string(),
            subject: "s".to_string(),
            counts: Some((2, 0)),
        };
        let preview = Preview {
            branch_oid: branch.commit.clone(),
            base_oid: "2222222222222222222222222222222222222222".to_string(),
            merge_base: "3333333333333333333333333333333333333333".to_string(),
            commits: vec!["c1 first".to_string()],
            records: Vec::new(),
            message: "subject\n\nbody line\n".to_string(),
            stat: " f | 1 +".to_string(),
            diff: "+added\n-removed\n".to_string(),
            note: None,
        };
        let lines = preview_lines(&branch, &preview, "main", 1_700_000_100);

        // 90 is bright black: most dark themes draw it against the background.
        assert!(
            lines.iter().all(|l| l.style.fg != Some(90)),
            "the pane must not pin text to bright black"
        );

        let body: Vec<&Line> = lines
            .iter()
            .filter(|l| l.text.trim_start().starts_with("body line"))
            .collect();
        assert_eq!(body.len(), 1, "expected the message body in the pane");
        assert!(
            body.iter().all(|l| l.style == Style::PLAIN),
            "the squash message reads at full contrast, not de-emphasised"
        );
    }
}
