//! Seat-side desktop tools. Revalidate live surfaces, route input and return
//! observations on either the physical or remote desktop.
use super::*;

/// `text` for between quotes on one line: what could end the quote, start a line or
/// hide is escaped. `str::escape_debug` also escapes combining marks, which are text.
fn quoted(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().flat_map(|c| {
        let escape =
            matches!(c, '"' | '\\' | '\u{E0000}'..='\u{E0FFF}') || crate::control::hidden(c);
        let escaped = escape.then(|| c.escape_debug());
        escaped.into_iter().flatten().chain((!escape).then_some(c))
    })
}

struct Quoted<'a>(&'a str);

impl std::fmt::Display for Quoted<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use std::fmt::Write;
        quoted(self.0).try_for_each(|c| f.write_char(c))
    }
}

impl Runtime {
    // Same public tile eligibility as a requested native observation.
    pub(crate) fn visible_sample(&self, tag: u8) -> Option<String> {
        let target = td_agent_prompt::WatchTarget::from_tag(tag)?;
        if !self.agent_capture_enabled
            || self.dragging.is_some()
            || self.desktop.prompt.is_some()
            || self.scene.screenshot.prompt.is_some()
            || if self.desktop.attached {
                !self.desktop_available() || self.desktop.launcher.is_some()
            } else {
                !self.agent_scene_available() || self.scene.modal()
            }
        {
            return None;
        }
        let size = self.desktop_dimensions();
        let tiles = self.scene.tiled_placements(size.width, size.height);
        if !self.scene.clear_of_popups(&tiles) {
            return None;
        }
        let mut out = String::new();
        for t in tiles
            .into_iter()
            .filter(|t| t.visible && t.rect.width > 0 && t.rect.height > 0)
        {
            let key = t.key;
            let app = self.scene.app_id(key).unwrap_or_default();
            if !target.includes(app) {
                continue;
            }
            if !self.scene.is_mapped(key) || self.topmost_parented(key) != key {
                continue;
            }
            let title = self.scene.title(key).unwrap_or_default();
            let text = self
                .scene
                .eligible_description(key, t.rect, self.scene.surface(key)?)
                .unwrap_or_default();
            if target.terminal && text.trim().is_empty() {
                continue;
            }
            let prior = out.len();
            crate::allocation::write_fmt_in(
                &self.admission,
                &mut out,
                format_args!(
                    "{:?} {:?}\0{text}\0",
                    app.get(..app.floor_char_boundary(128))?,
                    title.get(..title.floor_char_boundary(256))?
                ),
            )
            .ok()?;
            if out.len() > 61440 {
                out.truncate(prior);
                break;
            }
        }
        (!out.is_empty()).then_some(out)
    }

    fn registry_app(&self, key: SurfaceKey) -> Option<crate::screenshot::App> {
        let id = self.scene.app_id(key)?;
        self.launcher_rows
            .iter()
            .find(|r| r.app_id == id)
            .and_then(|row| crate::screenshot::App::installed(&row.name))
    }

    fn prompt_label(&self, key: SurfaceKey) -> Option<&'static str> {
        match self.scene.app_id(key)? {
            "td-term" => Some("td-term"),
            "td-mail" => Some("td-mail"),
            "td-news" => Some("td-news"),
            "td-web" => Some("td-web"),
            "firefox" => Some("firefox"),
            "org.mozilla.firefox" => Some("org.mozilla.firefox"),
            id if self.launcher_rows.iter().any(|r| r.app_id == id) => Some("installed"),
            _ => None,
        }
    }

    // Client labels narrow the choices. They do not authenticate a window.
    pub(super) fn prompt_tiles(&self) -> impl Iterator<Item = crate::screenshot::PromptTile> + '_ {
        let size = self.desktop_dimensions();
        let tiles = self.scene.tiled_placements(size.width, size.height);
        let clear = self.agent_scene_available() && self.scene.clear_of_popups(&tiles);
        tiles.into_iter().filter_map(move |tile| {
            let key = tile.key;
            let app = self.prompt_label(key)?;
            (clear
                && tile.visible
                && tile.rect.width > 0
                && tile.rect.height > 0
                && self.scene.is_mapped(key)
                && self.topmost_parented(key) == key)
                .then(|| crate::screenshot::PromptTile {
                    registry: self.registry_app(key),
                    app,
                    surface: crate::commit::Target {
                        key,
                        generation: self.surface_generation(key),
                    },
                    rect: tile.rect,
                })
        })
    }

    pub(super) fn revalidate_prompt(&mut self) {
        self.lay_out_command();
        if let Some(mut plan) = self.prompt_mut().and_then(|p| p.apps.take()) {
            let result = self.check_app_plan(&mut plan);
            if let Some(p) = self.prompt_mut() {
                match result {
                    Ok(()) => p.apps = Some(plan),
                    Err(reason) => p.finish(reason),
                }
            }
            return;
        }
        let Some(target) = self.prompt_mut().and_then(|p| p.selected_tile()) else {
            return;
        };
        if !self.prompt_tiles().any(|now| now == target) {
            if let Some(p) = self.prompt_mut() {
                if let Some(draft) = &mut p.card.draft {
                    draft.target = None;
                } else {
                    p.page = None;
                }
            }
        }
    }

    fn pointer_hit(
        &self,
        key: SurfaceKey,
        aim: crate::screenshot::Aim,
    ) -> Option<crate::scene::SurfacePoint> {
        let size = self.desktop_dimensions();
        let tiles = self.scene.tiled_placements(size.width, size.height);
        let point =
            self.scene
                .tile_point(&tiles, aim.x.try_into().ok()?, aim.y.try_into().ok()?)?;
        if point.key.client != key.client
            || self.scene.mapped_subsurface_root(point.key) != Some(key)
        {
            return None;
        }
        Some(point)
    }

    pub(super) fn tile_label(&self, t: crate::screenshot::PromptTile) -> &str {
        if t.app == "installed" {
            self.scene.app_id(t.surface.key).unwrap_or_default()
        } else {
            t.app
        }
    }
    pub(super) fn navigation_choices(&self) -> Option<(crate::screenshot::Choices, String)> {
        let mut choices = [None; 8];
        let mut revisions = [0; 8];
        let mut text =
            crate::allocation::string_in(&self.admission, "Navigation choices\n").ok()?;
        let windows = self
            .prompt_tiles()
            .filter(|t| t.app != "td-term")
            .chain(self.prompt_tiles().filter(|t| t.app == "td-term"))
            .filter(|t| t.rect.width >= 64 && t.rect.height >= 48);
        for (i, (slot, t)) in choices.iter_mut().zip(windows).enumerate() {
            *slot = Some(t);
            crate::allocation::write_fmt_in(
                &self.admission,
                &mut text,
                format_args!(
                    "{} {} x={} y={} width={} height={}\n",
                    i + 1,
                    self.tile_label(t),
                    t.rect.x,
                    t.rect.y,
                    t.rect.width,
                    t.rect.height
                ),
            )
            .ok()?;
            if let Some((revision, names)) = self
                .native_text(t)
                .and_then(crate::screenshot::native_offer)
            {
                *revisions.get_mut(i)? = revision;
                crate::allocation::write_fmt_in(
                    &self.admission,
                    &mut text,
                    format_args!("Actions {} {revision} {names}\n", i + 1),
                )
                .ok()?;
            }
        }
        let workspace = self.scene.layout().active_workspace();
        // A later crop limits gestures but does not change the workspace.
        let mut layout = crate::sha256::Sha256::new();
        layout.update(&[workspace]);
        for tile in choices.iter().flatten() {
            layout.update(&tile.placement_key(workspace));
        }
        Some((
            crate::screenshot::Choices {
                tiles: choices,
                layout_key: layout.finalize(),
                terminals: self
                    .scene
                    .mapped_app_ids()
                    .filter(|(_, app)| *app == "td-term")
                    .count(),
                revisions,
                samples: [None; 8],
                digests: [None; 8],
                workspace,
            },
            text,
        ))
    }

    fn check_app_plan(&self, plan: &mut AppPlan) -> Result<(), &'static [u8]> {
        let size = self.desktop_dimensions();
        let tiles = self.scene.tiled_placements(size.width, size.height);
        let layout = self.scene.layout();
        if Instant::now() >= plan.until {
            return Err(b"App request expired. Check the windows and ask again.");
        }
        if !self.agent_scene_available()
            || !self.scene.clear_of_popups(&tiles)
            || layout.active_workspace() != plan.layout.workspace
            || tiles.iter().any(|t| layout.is_fullscreen(t.key))
        {
            return Err(b"Desktop changed or busy. Close menus and exit fullscreen.");
        }
        let launching = plan.layout.starting().is_some();
        plan.layout.refresh(
            tiles.len(),
            |app, prior| self.validate_app_window(&tiles, app, prior, launching),
            || self.scene.spare_for_columns(),
        )
    }

    fn validate_app_window(
        &self,
        tiles: &[crate::layout::Placement],
        app: crate::screenshot::App,
        prior: Option<crate::screenshot::PromptTile>,
        launching: bool,
    ) -> Result<Option<crate::screenshot::PromptTile>, &'static [u8]> {
        if !crate::authority::consent::application_name(app.name()) {
            return Err(b"Unknown app.");
        }
        let mut matches = self.scene.mapped_app_ids().filter(|(_, id)| {
            app.matches(id)
                || matches!(app, crate::screenshot::App::Installed(_))
                    && self
                        .launcher_row(app.name())
                        .is_some_and(|r| r.app_id == *id)
        });
        let Some((key, _)) = matches.next() else {
            if prior.is_some() {
                return Err(b"Window closed or changed. Ask again.");
            }
            // launch_application borrows the starter across its repaint.
            if app == crate::screenshot::App::Term && self.desktop.authority.is_some() {
                return Ok(None);
            }
            if (!launching && self.starter.is_none())
                || self.launcher_row(app.name()).is_none()
                || self.application_installed(app.name()) != Some(Some(true))
            {
                return Err(b"Cannot start every app. Check installed apps in td-software.");
            }
            return Ok(None);
        };
        let Some(tile) = tiles
            .iter()
            .find(|t| t.key == key && t.visible && t.rect.width >= 64 && t.rect.height >= 48)
        else {
            return Err(b"Show each requested window on this workspace and ask again.");
        };
        if matches.next().is_some()
            || self.toplevel_parent(key).is_some()
            || self
                .toplevel_parents
                .iter()
                .any(|(k, r)| r.parent == key && self.scene.is_mapped(*k))
        {
            return Err(b"Use one window per app and close dialogs. Ask again.");
        }
        let surface = crate::commit::Target {
            key,
            generation: self.surface_generation(key),
        };
        // New windows resize their siblings. Only the launch phase
        // may bind new identities or accept the resulting reflow.
        if let Some(previous) = prior {
            if previous.surface != surface
                || previous.registry != self.registry_app(key)
                || previous.app != self.prompt_label(key).unwrap_or_default()
                || (!launching && previous.rect != tile.rect)
            {
                return Err(b"Window changed. Ask again.");
            }
        } else if !launching {
            return Err(b"Window appeared since the request. Ask again.");
        }
        Ok(Some(crate::screenshot::PromptTile {
            registry: self.registry_app(key),
            surface,
            rect: tile.rect,
            app: self.prompt_label(key).ok_or(b"Unknown app.".as_slice())?,
        }))
    }

    fn start_plan_app(&mut self, app: crate::screenshot::App) -> Result<(), String> {
        if app == crate::screenshot::App::Term {
            if !self
                .desktop
                .authority
                .as_ref()
                .is_some_and(|a| a.start(crate::authority::Program::Home))
            {
                if let Some(p) = self.prompt_mut() {
                    p.finish(b"Could not start terminal.");
                }
            }
            return Ok(());
        }
        let Some(starter) = self.starter.take() else {
            return Ok(());
        };
        let name = app.name();
        let mut failed = false;
        let owned = crate::allocation::string_in(&self.admission, name);
        let result = self.launch_application(name, || {
            let result = owned
                .map_err(|_| String::new())
                .and_then(|s| starter.supervise(crate::authority::Supervised::Start(s)));
            failed = result.is_err();
            result
        });
        self.starter = Some(starter);
        if failed {
            if let Some(p) = self.prompt_mut() {
                p.finish(b"Could not start app. Check the launcher and try again.");
            }
            // launch_application may already have painted the waiting card.
            if result.is_ok() && self.asking() {
                self.repaint();
            }
        }
        result
    }

    /// The launch watch covers one app. Advance on completion and on
    /// status ticks, never from a paint that observes a new window.
    pub(super) fn advance_app_starts(&mut self) -> Result<bool, String> {
        if self
            .prompt_mut()
            .is_some_and(|p| p.apps.is_some() && p.interrupt_disconnected())
        {
            return Ok(true);
        }
        let Some(mut plan) = self.prompt_mut().and_then(|p| p.apps.take()) else {
            return Ok(false);
        };
        let valid = self.check_app_plan(&mut plan);
        let idle = self.desktop_action_idle();
        let starting = plan.layout.starting();
        let waiting = starting == Some(crate::screenshot::App::Term)
            || self.launch.as_ref().is_some_and(|(row, pending)| {
                starting.is_some_and(|app| app.name() == row.name) && pending.blocks_start()
            });
        let Some(p) = self.prompt_mut().filter(|p| !p.card.paused) else {
            return Ok(false);
        };
        use td_agent_prompt::AppStep;
        match valid.and_then(|()| plan.layout.advance(waiting, idle)) {
            Err(reason) => p.finish(reason),
            Ok(AppStep::Wait) => {
                p.apps = Some(plan);
                return Ok(false);
            }
            Ok(AppStep::Start(app)) => {
                p.apps = Some(plan);
                self.start_plan_app(app)?;
            }
            Ok(AppStep::Focus(tile)) => {
                p.performed(plan.layout.workspace, b"Window focused.");
                self.focus_surface(tile.surface.key)?;
            }
            Ok(AppStep::Split(dst, a, b, c)) => {
                let (a, b) = (a.surface.key, b.surface.key);
                let arranged = match c {
                    Some(c) => {
                        self.scene
                            .arrange_columns(&self.admission, &[a, b, c.surface.key], dst)
                    }
                    None => self.scene.arrange_columns(&self.admission, &[a, b], dst),
                };
                if arranged {
                    if let Some(p) = self.prompt_mut() {
                        p.performed(dst, b"Windows arranged.");
                    }
                    self.settle(true)?;
                } else if let Some(p) = self.prompt_mut() {
                    p.finish(b"Could not arrange windows.");
                }
            }
        }
        Ok(true)
    }

    pub(super) fn desktop_action_idle(&self) -> bool {
        self.keyboard.idle()
            && self.pointer.idle()
            && self.desktop.buttons == 0
            && self.desktop.physical_buttons == 0
            && self.desktop.menu_keys == [0; 4]
            && self.desktop.menu_buttons == 0
    }

    pub(super) fn desktop_redraw(&mut self, key: SurfaceKey) {
        if let Some(t) = self.prompt_mut().and_then(|p| p.task.as_mut()) {
            if t.watch.is_some_and(|(tile, _)| tile.surface.key == key) {
                t.redrawn = true;
            }
        }
    }

    fn terminal_sample(
        &mut self,
        now: Instant,
        mut tile: crate::screenshot::PromptTile,
        link: &mut crate::screenshot::Link,
    ) -> Result<bool, ()> {
        let key = tile.surface.key;
        if !self.agent_capture_allowed()
            || self.surface_generation(key) != tile.surface.generation
            || !self.scene.is_mapped(key)
            || self.prompt_label(key) != Some("td-term")
        {
            if let Some(p) = self.prompt_mut() {
                p.finish(b"Stopped watching. Terminal or desktop unavailable.");
            }
            return Ok(true);
        }
        let size = self.desktop_dimensions();
        if let Some(now) = self
            .scene
            .views(size.width, size.height)
            .into_iter()
            .find(|p| p.key == key)
        {
            tile.rect = now.rect;
        }
        let text = if self.agent_scene_available() {
            self.scene
                .surface(key)
                .and_then(|s| self.scene.eligible_description(key, tile.rect, s))
                .unwrap_or_default()
        } else {
            ""
        };
        match link.sample(now, b'T', text.as_bytes())? {
            None => return Ok(false),
            Some(b'S') if !text.trim().is_empty() => {}
            _ => return Err(()),
        }
        let text = crate::allocation::string_in(&self.admission, text).map_err(|_| ())?;
        self.keep_result("watched terminal", &text)
            .map_err(|_| ())?;
        let task = self.prompt_mut().and_then(|p| p.task.as_mut()).ok_or(())?;
        task.monitor = None;
        task.summarizing = true;
        task.feedback = "summary";
        self.submit_prompt(false).map_err(|_| ())?;
        Ok(true)
    }

    pub(super) fn advance_desktop_task(&mut self, now: Instant) -> bool {
        if self
            .prompt_mut()
            .is_some_and(|p| p.interrupt_disconnected())
        {
            return true;
        }
        if self.prompt_mut().is_some_and(|p| p.lease_ended()) {
            if self.desktop.prompt.is_some() {
                self.desktop.prompt = None;
            } else {
                self.scene.screenshot.close();
                let _ = self.chooser_closed();
            }
            return true;
        }
        let Some(p) = self.prompt_mut() else {
            return false;
        };
        let Some(task) = &mut p.task else {
            return false;
        };
        if now >= task.until {
            p.finish(b"Task timed out.");
            return true;
        }
        if p.command.is_some() {
            return false;
        }
        let Some(mut link) = task.follow_up.take() else {
            return false;
        };
        let result = if let Some(tile) = task.monitor {
            self.terminal_sample(now, tile, &mut link)
        } else if let Some((at, workspace)) = task.ready {
            if now < at {
                Ok(false)
            } else {
                let query = task.query.is_some() || task.feedback == "replied";
                let native = task.native.filter(|_| task.query.is_none());
                let redrawing = task.watch.is_some() && !task.redrawn;
                let event = if let Some((tile, before)) = native {
                    if !self.prompt_tiles().any(|t| t == tile) {
                        b'X'
                    } else {
                        match self
                            .native_text(tile)
                            .and_then(crate::screenshot::native_offer)
                        {
                            Some((after, _)) if before != after => b'N',
                            _ => b'P',
                        }
                    }
                } else if query {
                    b'Q'
                } else if redrawing {
                    b'R'
                } else {
                    b'D'
                };
                let elapsed = (now.duration_since(at).as_millis() as u32).to_be_bytes();
                let data = if query && event != b'P' {
                    &[][..]
                } else {
                    elapsed.as_slice()
                };
                match link.sample(now, event, data) {
                    Ok(None) => Ok(false),
                    Ok(Some(b'C')) if !query => self.continue_action(workspace, false, event),
                    Ok(Some(b'L')) => self.continue_action(workspace, true, event),
                    _ => Err(()),
                }
            }
        } else {
            // Application launch is still waiting for its windows.
            Ok(false)
        };
        match result {
            Ok(false) => {
                if let Some(task) = self.prompt_mut().and_then(|p| p.task.as_mut()) {
                    task.follow_up = Some(link);
                }
                false
            }
            Ok(true) => true,
            Err(()) => {
                if let Some(p) = self.prompt_mut() {
                    p.finish(b"Desktop task interrupted. Ask again.");
                }
                true
            }
        }
    }

    fn continue_action(&mut self, workspace: u8, list: bool, event: u8) -> Result<bool, ()> {
        if !self.agent_scene_available()
            || !self.desktop_action_idle()
            || workspace != self.scene.layout().active_workspace()
        {
            if let Some(p) = self.prompt_mut() {
                p.finish(b"Desktop changed or busy. Task stopped.");
            }
            return Ok(true);
        }
        let watch = self.prompt_mut().and_then(|p| p.task.as_ref()?.watch);
        let feedback = watch.map(|(tile, before)| {
            if !self.prompt_tiles().any(|t| t == tile) {
                "moved"
            } else {
                match self.current_digest(tile) {
                    Some(after) if after == before => "unchanged",
                    Some(_) => "changed",
                    None => "unknown",
                }
            }
        });
        let p = self.prompt_mut().filter(|p| !p.card.paused).ok_or(())?;
        let task = p.task.as_mut().ok_or(())?;
        task.ready = None;
        task.watch = None;
        task.native = None;
        if task.query.take().is_some() {
            task.feedback = "timeout";
        } else if event == b'P' || event == b'X' {
            task.feedback = "unverified";
        } else if event == b'N' {
            task.feedback = "updated";
        } else if let Some(value) = feedback {
            task.feedback = value;
        }
        p.page = None;
        self.request_view(false, None, list).map_err(|_| ())?;
        Ok(true)
    }

    fn skipped_step(&mut self, workspace: u8, reason: &[u8]) {
        if let Some(p) = self.prompt_mut() {
            if let Some(t) = &mut p.task {
                t.skipped();
                p.performed(workspace, reason);
            } else {
                p.finish(reason);
            }
        }
    }

    pub(super) fn run_desktop_action(
        &mut self,
        choices: crate::screenshot::Choices,
        answer: &[u8],
    ) -> Result<(), String> {
        use crate::screenshot::DesktopAction;
        let text = crate::screenshot::action_text(answer).unwrap_or_default();
        let more = text.strip_prefix(b"MORE ");
        let command = more.unwrap_or(text).trim_ascii();
        if more.is_none() && command.starts_with(b"WAIT ") {
            if let Some(p) = self.prompt_mut() {
                p.finish(b"Waiting requires a follow-up round.");
            }
            return Ok(());
        }
        let Some(action) = DesktopAction::parse(choices, command) else {
            if more.is_some() {
                return self.inspect_window(choices, command);
            }
            if let Some(p) = self.prompt_mut() {
                p.finish(b"No action taken. Try a window, app or layout.");
            }
            return Ok(());
        };
        if !self.desktop_action_idle()
            || self.scene.layout().active_workspace() != choices.workspace
        {
            if let Some(p) = self.prompt_mut() {
                p.finish(b"Workspace changed or input busy. Ask again.");
            }
            return Ok(());
        }
        let mut until = Instant::now() + AppPlan::LIMIT;
        if let Some(mut task) = self.prompt_mut().and_then(|p| p.task.take()) {
            until = until.min(task.until);
            if !task.guard_input(&self.admission, &choices, &action) {
                if let Some(p) = self.prompt_mut() {
                    p.finish(b"Stopped before repeated or unobserved input. Ask again.");
                }
                return Ok(());
            }
            if more.is_some() {
                if let Some(p) = self.prompt_mut() {
                    p.task = Some(task);
                }
            }
        }
        let (target, step) = match action {
            DesktopAction::Apps(layout) => {
                if let Some(p) = self.prompt_mut() {
                    p.apps = Some(AppPlan { layout, until });
                }
                self.advance_app_starts()?;
                return Ok(());
            }
            DesktopAction::Window(target, step) => (target, step),
        };
        if !self.prompt_tiles().any(|now| now == target) {
            if matches!(step, crate::screenshot::Step::Wait) {
                if let Some(p) = self.prompt_mut() {
                    p.finish(b"Window changed or unavailable. Ask again.");
                }
                return Ok(());
            }
            self.skipped_step(
                choices.workspace,
                b"Window changed or unavailable. Ask again.",
            );
            return Ok(());
        }
        let key = target.surface.key;
        use crate::input::Gesture;
        let (keys, page) = match step {
            crate::screenshot::Step::Wait => {
                if let Some(p) = self.prompt_mut() {
                    p.performed(choices.workspace, b"Waiting for a window update...");
                }
                return Ok(());
            }
            crate::screenshot::Step::Focus => (None, None),
            crate::screenshot::Step::Page { down, baseline } => (
                Some(Gesture::Stroke(if down { 109 } else { 104 }, 0)),
                Some((down, baseline)),
            ),
            crate::screenshot::Step::Keys {
                typing,
                command,
                digest,
            } => {
                let Some(gesture) = Gesture::browser(target.app, typing, command)
                    .filter(|_| self.current_digest(target) == Some(digest))
                else {
                    self.skipped_step(
                        choices.workspace,
                        b"Window changed or command unavailable here. Ask again.",
                    );
                    return Ok(());
                };
                (Some(gesture), None)
            }
            crate::screenshot::Step::Pointer(aim) => {
                let Some(point) = self.pointer_hit(key, aim) else {
                    self.skipped_step(choices.workspace, b"Pointer target unavailable. Ask again.");
                    return Ok(());
                };
                return self.send_pointer_action(target, aim, point);
            }
        };
        if keys.is_some()
            && !self
                .keyboard_subscribers
                .get(&key.client)
                .is_some_and(KeyboardSender::accepts_keys)
        {
            if let Some(p) = self.prompt_mut() {
                p.finish(b"Window cannot accept keys.");
            }
            return Ok(());
        }
        // Route enter before paging, then settle the layout once.
        let changed = self.scene.focus_key(key);
        let focus = self.refresh_keyboard_focus();
        let delivered = focus.is_ok()
            && self.keyboard_target() == Some(key)
            && keys.is_none_or(|gesture| self.send_keys(key, gesture));
        if let Some(p) = self.prompt_mut() {
            if !delivered {
                p.finish(b"Navigation unavailable. Check the window.");
            } else if let Some((down, baseline)) = page {
                p.performed(
                    choices.workspace,
                    if down {
                        b"Page Down sent"
                    } else {
                        b"Page Up sent"
                    },
                );
                p.page = Some((target, baseline));
            } else {
                p.performed(
                    choices.workspace,
                    if keys.is_some() {
                        b"Keys sent."
                    } else {
                        b"Window focused."
                    },
                );
            }
        }
        if changed {
            self.settle(true)?;
        }
        focus
    }

    fn current_digest(&self, tile: crate::screenshot::PromptTile) -> Option<[u8; 32]> {
        let size = self.desktop_dimensions();
        let (width, height) = (size.width, size.height);
        let key = tile.surface.key;
        crate::desktop::geometry(width, height, 0)?;
        let mut pixels =
            crate::allocation::filled_vec(&self.admission, width * height * 4, 0u8).ok()?;
        self.scene
            .render_screenshot(&mut pixels, width, height, width * 4);
        self.scene
            .pointer_digest(key, tile.rect, &pixels, width * 4, |k| {
                self.surface_generation(k)
            })
    }

    fn send_pointer_action(
        &mut self,
        tile: crate::screenshot::PromptTile,
        aim: crate::screenshot::Aim,
        point: crate::scene::SurfacePoint,
    ) -> Result<(), String> {
        let size = self.desktop_dimensions();
        let (width, height) = (size.width, size.height);
        let key = tile.surface.key;
        let available = self
            .keyboard_subscribers
            .get(&key.client)
            .is_some_and(|s| s.pointer_active.load(Ordering::Acquire) && s.queue.is_open());
        // Check live pixels under the same runtime lock as the hit test
        // and input delivery, even between viewer frames.
        if !available || self.current_digest(tile) != Some(aim.digest) {
            self.skipped_step(
                self.scene.layout().active_workspace(),
                b"Pointer unavailable or window changed. Ask again.",
            );
            return Ok(());
        }
        let time = self.desktop.time();
        let buttons = [PointerButtonState::Pressed, PointerButtonState::Released].map(|state| {
            PointerButtonInput {
                time,
                button: POINTER_BUTTON_LEFT,
                state,
            }
        });
        let destination = PointerTarget {
            surface: point.key,
            x: point.x,
            y: point.y,
        };
        let Some(mut staged) = self.pointer.stage_idle() else {
            if let Some(p) = self.prompt_mut() {
                p.finish(b"Input busy. Ask again.");
            }
            return Ok(());
        };
        // A single routed frame keeps the press and release together.
        // Never send the report through shell buttons or physical gestures.
        let report = staged
            .frame(
                time,
                Some(destination),
                None,
                if aim.click { &buttons } else { &[] },
                PointerScroll::default(),
                |_| false,
            )
            .inspect_err(|_| {
                if let Some(p) = self.prompt_mut() {
                    p.finish(b"Could not move pointer. Ask again.");
                }
            })?;
        // The only other possible recipient is the previous hover owner.
        // Defer its Leave until the new recipient accepts the whole frame.
        let mut leave = None;
        let mut delivered = !aim.click && report.frames.is_empty();
        for frame in report.frames {
            if frame.client == key.client {
                delivered = self
                    .keyboard_subscribers
                    .get(&key.client)
                    .is_some_and(|s| s.pointer_active.load(Ordering::Acquire))
                    && self.queue_transient_delivery(key.client, KeyboardDelivery::Pointer(frame));
            } else {
                leave = Some(frame);
            }
        }
        if !delivered {
            if let Some(p) = self.prompt_mut() {
                p.finish(b"Could not queue pointer action. Check the window.");
            }
            return Ok(());
        }
        if let Some(frame) = leave {
            self.publish_pointer_frame(frame);
        }
        self.pointer = staged;
        let fraction = |n: usize, extent: usize| Fraction {
            numerator: n as u32,
            denominator: extent as u32,
        };
        self.scene.place_pointer(
            fraction(aim.x, width),
            fraction(aim.y, height),
            width,
            height,
        );
        let workspace = self.scene.layout().active_workspace();
        if let Some(p) = self.prompt_mut() {
            p.performed(
                workspace,
                if aim.click {
                    b"Clicked."
                } else {
                    b"Pointer moved."
                },
            );
            p.card.paused = p.task.is_none();
        }
        let focused = aim.click && self.scene.focus_key(key);
        self.settle(focused)
    }

    fn send_keys(&mut self, key: SurfaceKey, gesture: crate::input::Gesture<'_>) -> bool {
        let Some(sender) = self
            .keyboard_subscribers
            .get(&key.client)
            .filter(|s| s.keyboard_active.load(Ordering::Acquire))
        else {
            return false;
        };
        let Some(events) =
            self.keyboard
                .gesture(&self.admission, key, gesture, self.desktop.time())
        else {
            return false;
        };
        match sender.try_send(KeyboardDelivery::Keys(events)) {
            KeyboardQueueResult::Sent => true,
            KeyboardQueueResult::Overflowed => false,
            KeyboardQueueResult::Closed => {
                self.keyboard_subscribers.remove(&key.client);
                false
            }
        }
    }

    pub(super) fn request_view(
        &mut self,
        observe: bool,
        crop: Option<crate::screenshot::PromptTile>,
        list: bool,
    ) -> Result<(), String> {
        if !self.agent_scene_available() {
            if let Some(p) = self.prompt_mut() {
                p.finish(b"Desktop unavailable.");
            }
            return Ok(());
        }
        if let Some(p) = self.desktop.prompt.as_mut().filter(|p| p.task.is_none()) {
            p.forwarded = false;
        }
        let Some((mut choices, mut header)) = self.navigation_choices() else {
            if let Some(p) = self.prompt_mut() {
                p.finish(b"Could not prepare desktop choices.");
            }
            return Ok(());
        };
        let prefix = "Navigation choices\n";
        let mut names = String::new();
        if list {
            names = std::mem::take(&mut header);
            crate::allocation::push_str_in(&self.admission, &mut header, prefix)
                .map_err(|_| String::new())?;
        } else if !observe || crop.is_some() {
            header.truncate(prefix.len());
            if let Some(target) = crop {
                let index = choices
                    .tiles
                    .iter()
                    .position(|v| *v == Some(target))
                    .ok_or_else(String::new)?;
                let r = target.rect;
                crate::allocation::write_fmt_in(
                    &self.admission,
                    &mut header,
                    format_args!(
                        "{} {} x={} y={} width={} height={}\n",
                        index + 1,
                        self.tile_label(target),
                        r.x,
                        r.y,
                        r.width,
                        r.height
                    ),
                )
                .map_err(|_| String::new())?;
            }
        }
        if let Some(p) = self
            .desktop
            .prompt
            .as_mut()
            .or(self.scene.screenshot.prompt.as_mut())
        {
            let task = p.task.get_or_insert_with(crate::screenshot::Task::new);
            task.follow_up = None;
            task.observed = observe;
            task.listed = observe || list;

            if crate::allocation::write_fmt_in(
                &self.admission,
                &mut header,
                format_args!(
                    "Round {}/{}\nResult {} {}\n{}",
                    task.steps + 1,
                    task.limit,
                    std::mem::replace(&mut task.feedback, "ok"),
                    task.evidence.len(),
                    std::mem::take(&mut task.evidence)
                ),
            )
            .is_err()
            {
                p.finish(b"Could not prepare task context.");
                return Ok(());
            }
        }
        if list {
            let names = names.strip_prefix(prefix).unwrap_or_default();
            let workspace = self.scene.layout().active_workspace();
            let size = self.desktop_dimensions();
            crate::allocation::write_fmt_in(
                &self.admission,
                &mut header,
                format_args!(
                    "\nWorkspace {workspace}, logical desktop {}x{}\n{names}",
                    size.width, size.height
                ),
            )
            .map_err(|_| String::new())?;
        }
        let (capture, context) = if observe {
            let size = self.desktop_dimensions();
            let (width, height) = (size.width, size.height);
            let Some(mut pixels) = crate::desktop::geometry(width, height, 0).and_then(|_| {
                crate::allocation::filled_vec(&self.admission, width * height * 4, 0u8).ok()
            }) else {
                if let Some(p) = self.prompt_mut() {
                    p.finish(b"Desktop sharing unavailable");
                }
                return Ok(());
            };
            self.scene
                .render_screenshot(&mut pixels, width, height, width * 4);
            choices.digests = choices.tiles.map(|tile| {
                let tile = tile?;
                self.scene
                    .pointer_digest(tile.surface.key, tile.rect, &pixels, width * 4, |k| {
                        self.surface_generation(k)
                    })
            });
            choices.samples = choices.tiles.map(|tile| tile?.sample(&pixels, width * 4));
            if let Some(target) = crop {
                if !choices.tiles.contains(&Some(target)) {
                    return Err(String::new());
                }
                for slot in &mut choices.tiles {
                    if *slot != Some(target) {
                        *slot = None;
                    }
                }
                let r = target.rect;
                if r.x.saturating_add(r.width) > width || r.y.saturating_add(r.height) > height {
                    return Err(String::new());
                }
                for y in 0..r.height {
                    let src = ((y + r.y) * width + r.x) * 4;
                    pixels.copy_within(src..src + r.width * 4, y * r.width * 4);
                }
                pixels.truncate(r.width * r.height * 4);
                crate::allocation::write_fmt_in(
                    &self.admission,
                    &mut header,
                    format_args!(
                        "\nWindow crop {} origin x={} y={}\n",
                        self.tile_label(target),
                        r.x,
                        r.y
                    ),
                )
                .map_err(|_| String::new())?;
                (
                    Capture {
                        width: r.width,
                        height: r.height,
                        pixels,
                    },
                    header,
                )
            } else {
                (
                    Capture {
                        width,
                        height,
                        pixels,
                    },
                    self.scene.describe_windows(width, height, header),
                )
            }
        } else {
            (
                Capture {
                    width: 0,
                    height: 0,
                    pixels: Vec::new(),
                },
                header,
            )
        };
        let id = self.agent_serial.checked_add(1).ok_or_else(String::new)?;
        self.agent_serial = id;
        let launched = match self.prompt_mut().and_then(|p| p.receipt.as_mut()) {
            Some((_, stream)) => {
                if stream.write_all(b"N").is_err() {
                    if let Some(p) = self.prompt_mut() {
                        p.finish(b"Lost contact with td-agent. Ask again.");
                    }
                    return Ok(());
                }
                true
            }
            None => self.wake_agent(),
        };
        let Some(prompt) = self.prompt_mut() else {
            return Ok(());
        };
        if launched {
            prompt.choices = Some(choices);
            prompt.context = context;
            prompt.card.success = false;
            prompt.card.preview(&[]);
            let until = Instant::now() + Duration::from_secs(90);
            prompt.pending = Some((
                id,
                prompt
                    .task
                    .as_ref()
                    .map_or(until, |task| task.until.min(until)),
                Some(capture),
            ));
        } else {
            prompt.finish(b"Could not start td-agent");
        }
        Ok(())
    }

    pub(crate) fn register_reader(&mut self, client: u64, object: u32) {
        if let Some(sender) = self.keyboard_subscribers.get_mut(&client) {
            sender.reader = Some(object);
        }
    }

    fn keep_window_result(
        &mut self,
        tile: crate::screenshot::PromptTile,
        text: &str,
    ) -> Result<(), String> {
        let label = crate::allocation::string_in(&self.admission, self.tile_label(tile))
            .map_err(|_| String::new())?;
        self.keep_result(&label, text)
    }
    fn keep_result(&mut self, label: &str, text: &str) -> Result<(), String> {
        self.desktop
            .prompt
            .as_mut()
            .or(self.scene.screenshot.prompt.as_mut())
            .and_then(|p| p.task.as_mut())
            .ok_or_else(String::new)?
            .remember(&self.admission, label, text)
    }

    pub(crate) fn search_reply(&mut self, client: u64, serial: u64, text: &str) {
        let Some((tile, expected)) = self.prompt_mut().and_then(|p| p.task.as_ref()?.query) else {
            return;
        };
        if client != tile.surface.key.client
            || serial != expected
            || !self.prompt_tiles().any(|t| t == tile)
        {
            return;
        }
        let workspace = self.scene.layout().active_workspace();
        if !self.prompt_mut().is_some_and(|p| {
            !p.card.paused
                && p.task.as_ref().is_some_and(|t| {
                    t.ready
                        .is_some_and(|(at, w)| w == workspace && Instant::now() < at)
                })
        }) {
            return;
        }
        let ok = self
            .keep_window_result(
                tile,
                if text.is_empty() {
                    "No matches in local history."
                } else {
                    text
                },
            )
            .is_ok();
        if let Some(p) = self.prompt_mut() {
            if !ok {
                p.finish(b"Could not prepare the app reply.");
            } else if let Some(task) = &mut p.task {
                task.query = None;
                task.feedback = "replied";
                task.ready = Some((Instant::now(), workspace));
            }
        }
    }

    fn layout_available(&self) -> bool {
        let size = self.desktop_dimensions();
        self.agent_scene_available()
            && self.desktop_action_idle()
            && self
                .scene
                .clear_of_popups(&self.scene.tiled_placements(size.width, size.height))
    }

    pub(crate) fn task_management_live(&mut self, id: u64) -> bool {
        self.layout_live(id) && self.prompt_mut().is_some_and(|p| p.lease.is_none())
    }
    pub(crate) fn layout_live(&mut self, id: u64) -> bool {
        let ws = self.scene.layout().active_workspace();
        self.agent_live(id)
            && self.layout_available()
            && self.prompt_mut().is_some_and(|p| {
                !p.card.paused
                    && p.choices.is_some_and(|c| c.workspace == ws)
                    && p.task.as_ref().is_some_and(|t| {
                        !t.summarizing && t.can_continue() && Instant::now() < t.until
                    })
            })
    }

    fn tile_numbers(
        &mut self,
        choices: crate::screenshot::Choices,
        destination: u8,
        grid: &str,
    ) -> bool {
        let mut keys = Vec::new();
        let mut columns = Vec::new();
        for column in grid.split(',') {
            let before = keys.len();
            for value in column.split('+') {
                let [digit] = value.as_bytes() else {
                    return false;
                };
                let Some(tile) = choices
                    .tiles
                    .get(usize::from(digit.wrapping_sub(b'1')))
                    .copied()
                    .flatten()
                else {
                    return false;
                };
                if self.toplevel_parent(tile.surface.key).is_some()
                    || self
                        .toplevel_parents
                        .iter()
                        .any(|(k, r)| r.parent == tile.surface.key && self.scene.is_mapped(*k))
                    || keys.len() >= 8
                    || !self.prompt_tiles().any(|t| t == tile)
                    || crate::allocation::push_in(&self.admission, &mut keys, tile.surface.key)
                        .is_err()
                {
                    return false;
                }
            }
            if crate::allocation::push_in(
                &self.admission,
                &mut columns,
                (keys.len() - before) as u8,
            )
            .is_err()
            {
                return false;
            }
        }
        self.scene
            .arrange_grid(&self.admission, &keys, destination, &columns)
    }

    fn send_reader_event(&self, client: u64, opcode: u16, query: String) -> bool {
        self.keyboard_subscribers
            .get(&client)
            .is_some_and(|sender| {
                sender.reader.is_some_and(|object| {
                    matches!(
                        sender.try_send_transient(KeyboardDelivery::Search {
                            object,
                            serial: self.agent_serial,
                            opcode,
                            query
                        }),
                        KeyboardQueueResult::Sent
                    )
                })
            })
    }

    fn native_text(&self, tile: crate::screenshot::PromptTile) -> Option<&str> {
        let key = tile.surface.key;
        self.scene
            .eligible_description(key, tile.rect, self.scene.surface(key)?)
    }

    fn terminal_read(
        &self,
        tile: crate::screenshot::PromptTile,
    ) -> Option<crate::screenshot::TerminalRead> {
        let text = self.native_text(tile)?;
        crate::screenshot::TerminalRead::new(tile, text)
    }

    fn web_view(&self, tile: crate::screenshot::PromptTile) -> Option<u64> {
        if tile.app != "td-web" {
            return None;
        }
        let (header, _) = self.native_text(tile)?.split_once('\n')?;
        header.strip_prefix("Web view ")?.parse().ok()
    }

    pub(super) fn window_excerpts(
        &self,
        choices: &crate::screenshot::Choices,
        numbers: &[u8],
        listed: bool,
    ) -> Result<String, String> {
        if !(2..=4).contains(&numbers.len()) {
            return Err(String::new());
        }
        let limit = 3600 / numbers.len();
        let mut excerpts = String::new();
        for (i, digit) in numbers.iter().copied().enumerate() {
            if !(b'1'..=b'8').contains(&digit)
                || numbers.get(..i).is_none_or(|prev| prev.contains(&digit))
            {
                return Err(String::new());
            }
            let number = usize::from(digit - b'0');
            let target = choices
                .tiles
                .get(number - 1)
                .copied()
                .flatten()
                .filter(|t| listed && self.prompt_tiles().any(|now| now == *t));
            let (label, text) = if let Some(tile) = target {
                let text = self.native_text(tile).unwrap_or("Text unavailable.");
                let terminal = tile.app == "td-term"
                    && text
                        .lines()
                        .next()
                        .and_then(|line| line.strip_prefix("Terminal view "))
                        .is_some_and(|view| view.parse::<u64>().is_ok());
                let body = if terminal
                    || self.web_view(tile).is_some()
                    || crate::screenshot::native_offer(text).is_some()
                {
                    text.split_once('\n').map_or("", |(_, body)| body)
                } else {
                    text
                };
                (tile.app, body)
            } else {
                ("Unavailable", "List windows again.")
            };
            // Keep one quoted line per window, even when a client supplies headings.
            let mut end = 0;
            let mut upper = limit.min(text.len());
            while end < upper {
                let mid = (end + upper).div_ceil(2);
                let part = text
                    .get(..text.floor_char_boundary(mid))
                    .ok_or_else(String::new)?;
                if quoted(part).map(char::len_utf8).sum::<usize>() <= limit {
                    end = mid;
                } else {
                    upper = mid - 1;
                }
            }
            let end = text.floor_char_boundary(end);
            let excerpt = text.get(..end).ok_or_else(String::new)?;
            let suffix = if end < text.len() { " [truncated]" } else { "" };
            crate::allocation::write_fmt_in(
                &self.admission,
                &mut excerpts,
                format_args!("Window {number} {label} \"{}\"{suffix}\n", Quoted(excerpt)),
            )
            .map_err(|_| String::new())?;
        }
        Ok(excerpts)
    }

    fn inspect_window(
        &mut self,
        choices: crate::screenshot::Choices,
        op: &[u8],
    ) -> Result<(), String> {
        let listed = self
            .prompt_mut()
            .and_then(|p| p.task.as_ref())
            .is_some_and(|t| t.listed);
        if op == b"APPS" {
            let mut names = crate::allocation::string_in(
                &self.admission,
                if self.desktop.authority.is_some() {
                    "term"
                } else {
                    ""
                },
            )
            .map_err(|_| String::new())?;
            for row in &self.launcher_rows {
                if row.name != "term"
                    && self.application_installed(&row.name) == Some(Some(true))
                    && names.len() < 3900
                {
                    let prefix = if matches!(row.name.as_str(), "mail" | "news" | "firefox") {
                        ""
                    } else {
                        "@"
                    };
                    crate::allocation::write_fmt_in(
                        &self.admission,
                        &mut names,
                        format_args!(" {prefix}{}={}", row.name, row.app_id),
                    )
                    .map_err(|_| String::new())?;
                }
            }
            for (key, _) in self.scene.mapped_app_ids() {
                if names.len() > 3890 {
                    break;
                }
                let Some(ws) = self.scene.workspace_of(key) else {
                    continue;
                };
                let Some(label) = self.prompt_label(key) else {
                    continue;
                };
                let registry = self.registry_app(key);
                let (at, name) = if let Some(ref app) = registry {
                    ("@", app.name())
                } else {
                    ("", label)
                };
                crate::allocation::write_fmt_in(
                    &self.admission,
                    &mut names,
                    format_args!("\nworkspace {ws} {at}{name}"),
                )
                .map_err(|_| String::new())?;
            }
            self.keep_result("installed registry", &names)?;
            return self.request_view(false, None, true);
        }
        if op == b"TERMINAL" && listed && self.layout_available() {
            let count = self
                .scene
                .mapped_app_ids()
                .filter(|(_, app)| *app == "td-term")
                .count();
            let p = self.prompt_mut().ok_or_else(String::new)?;
            let task = p.task.as_mut().ok_or_else(String::new)?;
            if choices.terminals != count || task.terminal_count.is_some_and(|n| n >= count) {
                p.finish(b"Waiting for a previous terminal. Check windows before retrying.");
                return Ok(());
            }
            task.terminal_count = Some(count);
            task.feedback = "done";
            p.performed(choices.workspace, b"Starting terminal.");
            return self.start_plan_app(crate::screenshot::App::Term);
        }
        if op.starts_with(b"TILE ") || op.starts_with(b"SWITCH ") || op.starts_with(b"MOVE ") {
            let mut parts = std::str::from_utf8(op).unwrap_or_default().split(' ');
            let action = parts.next();
            let destination = parts
                .next()
                .and_then(|v| v.parse::<u8>().ok())
                .filter(|n| (1..=9).contains(n));
            let grid = parts.next();
            let ok = if self.layout_available() && parts.next().is_none() {
                match (action, destination, grid) {
                    (Some("SWITCH"), Some(n), None) => {
                        self.switch_workspace(n)?;
                        true
                    }
                    (Some("MOVE"), Some(n), Some(number)) if listed => {
                        let tile = number
                            .parse::<usize>()
                            .ok()
                            .and_then(|i| choices.tiles.get(i.checked_sub(1)?))
                            .copied()
                            .flatten();
                        if let Some(t) = tile.filter(|t| {
                            self.prompt_tiles().any(|now| now == *t)
                                && !self
                                    .toplevel_parents
                                    .values()
                                    .any(|r| r.parent == t.surface.key)
                                && !self.scene.layout().is_fullscreen(t.surface.key)
                        }) {
                            matches!(self.control_send(t.surface.key, n)?, Sent::Done)
                        } else {
                            false
                        }
                    }
                    (Some("TILE"), Some(n), Some(spec)) if listed => {
                        if self.tile_numbers(choices, n, spec) {
                            self.settle(true)?;
                            true
                        } else {
                            false
                        }
                    }
                    _ => false,
                }
            } else {
                false
            };
            if !ok {
                if let Some(task) = self.prompt_mut().and_then(|p| p.task.as_mut()) {
                    task.feedback = "skipped";
                }
            }
            if ok && action == Some("MOVE") {
                if let Some(task) = self.prompt_mut().and_then(|p| p.task.as_mut()) {
                    task.feedback = "done";
                }
                return self.inspect_window(choices, b"APPS");
            }
            self.keep_result(
                "window manager",
                if ok {
                    "Layout applied."
                } else {
                    "No changes. Check window numbers and choose an empty workspace for a subset."
                },
            )?;
            return self.request_view(false, None, true);
        }
        if let Some(numbers) = op.strip_prefix(b"VIEWS ") {
            let text = self.window_excerpts(&choices, numbers, listed)?;
            self.keep_result("selected windows", &text)?;
            return self.request_view(false, None, true);
        }
        if op == b"LIST" {
            return self.request_view(false, None, true);
        }
        let valid_text = |rest: &[u8], max| matches!(rest,[b'1'..=b'8',b' ',query @ ..] if (1..=max).contains(&query.len()) && query.iter().any(u8::is_ascii_graphic) && query.iter().all(|b|(32..=126).contains(b)));
        let keys = crate::screenshot::terminal_keys(op);
        let web = op
            .strip_prefix(b"WEB ")
            .and_then(|q| q.strip_suffix(b"|"))
            .filter(|q| valid_text(q, 100))
            .and_then(|q| std::str::from_utf8(q.get(2..)?).ok());
        let native = op.starts_with(b"APP ");
        let single = [b"READ ".as_slice(), b"CROP ", b"WATCH ", b"TERM "]
            .iter()
            .any(|verb| matches!(op.strip_prefix(*verb), Some([b'1'..=b'8'])));
        if !single
            && !op
                .strip_prefix(b"SEARCH ")
                .is_some_and(|q| valid_text(q, 128))
            && web.is_none()
            && keys.is_none()
            && !native
        {
            return Err(String::new());
        }
        let target = op
            .split(|b| *b == b' ')
            .nth(1)
            .and_then(|word| {
                let [digit] = word else {
                    return None;
                };
                choices
                    .tiles
                    .get(usize::from(digit.checked_sub(b'1')?))
                    .copied()
                    .flatten()
            })
            .filter(|t| listed && self.prompt_tiles().any(|now| now == *t));
        if (keys.is_some() || op.starts_with(b"WATCH ") || op.starts_with(b"TERM "))
            && target.is_none_or(|t| t.app != "td-term")
        {
            return Err(String::new());
        }
        let web_action = if let Some(command) = web {
            let read = self
                .prompt_mut()
                .and_then(|p| p.task.as_mut()?.web_read.take());
            let current = target.and_then(|tile| Some((tile, self.web_view(tile)?)));
            let Some((_, view)) =
                current.filter(|c| Some(*c) == read && self.desktop_action_idle())
            else {
                if let Some(task) = self.prompt_mut().and_then(|p| p.task.as_mut()) {
                    task.feedback = "skipped";
                }
                self.keep_result(
                    "browser",
                    "Action skipped. Read the available browser window again.",
                )?;
                return self.request_view(false, None, true);
            };
            Some((view, command))
        } else {
            None
        };
        if let Some(tile) = target {
            if op.starts_with(b"WATCH ") {
                if let Some(p) = self.prompt_mut() {
                    if let Some(task) = p.task.as_mut() {
                        task.monitor = Some(tile);
                        p.card.preview(b"Watching terminal.");
                        p.card.paused = true;
                    }
                }
                if self.desktop.prompt.is_none() {
                    self.refresh_focus()?;
                }
                return Ok(());
            }
            let opcode = if native {
                2
            } else if keys.is_some() {
                1
            } else {
                0
            };
            let mut revision = None;
            let query = if native {
                let call = self
                    .native_text(tile)
                    .and_then(|live| choices.native_request(op, live))
                    .filter(|_| self.desktop_action_idle())
                    .filter(|(_, payload)| {
                        self.desktop
                            .prompt
                            .as_mut()
                            .or(self.scene.screenshot.prompt.as_mut())
                            .and_then(|p| p.task.as_mut())
                            .is_some_and(|t| t.accept_native(&self.admission, tile, payload))
                    });
                let Some((before, payload)) = call else {
                    if let Some(task) = self.prompt_mut().and_then(|p| p.task.as_mut()) {
                        task.feedback = "skipped";
                    }
                    self.keep_window_result(
                        tile,
                        "Action repeated, unavailable or view changed. Inspect again.",
                    )?;
                    return self.request_view(false, None, true);
                };
                revision = Some((tile, before));
                Some(
                    crate::allocation::string_in(&self.admission, payload)
                        .map_err(|_| String::new())?,
                )
            } else if let Some((view, command)) = web_action {
                // Ordinary desktop searches are ASCII only.
                let mut payload = String::new();
                crate::allocation::write_fmt_in(
                    &self.admission,
                    &mut payload,
                    format_args!("\u{e000}{view} {command}"),
                )
                .map_err(|_| String::new())?;
                Some(payload)
            } else if let Some(keys) = keys {
                let accepted = self.terminal_read(tile).filter(|read| {
                    self.desktop_action_idle()
                        && self
                            .desktop
                            .prompt
                            .as_mut()
                            .or(self.scene.screenshot.prompt.as_mut())
                            .and_then(|p| p.task.as_mut())
                            .is_some_and(|task| task.accept_keys(&self.admission, *read, keys))
                });
                let Some(read) = accepted else {
                    if let Some(p) = self.prompt_mut() {
                        p.finish(b"No keys sent. Read the live terminal again before typing.");
                    }
                    return Ok(());
                };
                let mut payload = String::new();
                crate::allocation::write_fmt_in(
                    &self.admission,
                    &mut payload,
                    format_args!("\x01{}:{}{}", read.view, keys.0, keys.1),
                )
                .map_err(|_| String::new())?;
                Some(payload)
            } else if let Some(arg) = op.strip_prefix(b"SEARCH ") {
                let text = arg
                    .get(2..)
                    .and_then(|q| std::str::from_utf8(q).ok())
                    .ok_or_else(String::new)?;
                Some(
                    crate::allocation::string_in(&self.admission, text)
                        .map_err(|_| String::new())?,
                )
            } else {
                None
            };
            if let Some(query) = query {
                let serial = self.agent_serial;
                if self.send_reader_event(tile.surface.key.client, opcode, query) {
                    if let Some(task) = self.prompt_mut().and_then(|p| p.task.as_mut()) {
                        task.query = Some((tile, serial));
                        task.native = revision;
                        task.ready =
                            Some((Instant::now() + Duration::from_secs(8), choices.workspace));
                    }
                    return Ok(());
                }
                if let Some(task) = self.prompt_mut().and_then(|p| p.task.as_mut()) {
                    if native || keys.is_some() {
                        // No event was queued. Release just this input's signature.
                        task.skipped();
                    } else {
                        task.feedback = "skipped";
                    }
                }
                self.keep_window_result(
                    tile,
                    if native {
                        "Could not deliver the app action."
                    } else if keys.is_some() {
                        "Could not deliver keystrokes to the terminal."
                    } else if web_action.is_some() {
                        "Browser action unavailable."
                    } else {
                        "Search unavailable. Check that the app supports search."
                    },
                )?;
                return self.request_view(false, None, true);
            }
            if op.starts_with(b"CROP ") {
                return self.request_view(true, Some(tile), false);
            }
        }
        let text = if let Some(tile) = target {
            self.native_text(tile)
                .unwrap_or("Text unavailable. Request window pixels if needed.")
        } else {
            "List windows again."
        };
        let text =
            crate::allocation::string_in(&self.admission, text).map_err(|_| String::new())?;
        if let Some(tile) = target {
            let mut label = String::new();
            let number = choices
                .tiles
                .iter()
                .position(|t| *t == Some(tile))
                .ok_or_else(String::new)?
                + 1;
            crate::allocation::write_fmt_in(
                &self.admission,
                &mut label,
                format_args!("{} window {number}", self.tile_label(tile)),
            )
            .map_err(|_| String::new())?;
            let read = crate::screenshot::TerminalRead::new(tile, &text);
            let web_read = self.web_view(tile).map(|view| (tile, view));
            if let Some(task) = self.prompt_mut().and_then(|p| p.task.as_mut()) {
                task.terminal_read = read;
                task.web_read = web_read;
            }
            let body = if read.is_some() || web_read.is_some() {
                text.split_once('\n')
                    .map_or(text.as_str(), |(_, body)| body)
            } else {
                text.as_str()
            };
            self.keep_result(&label, body)?;
        } else {
            if let Some(task) = self.prompt_mut().and_then(|p| p.task.as_mut()) {
                task.feedback = "skipped";
            }
            self.keep_result("Unavailable", &text)?;
        }
        self.request_view(false, None, true)
    }

    pub(crate) fn apply_tool(
        &mut self,
        id: u64,
        answer: &[u8],
        stream: std::os::unix::net::UnixStream,
    ) -> Result<(), String> {
        if !self.agent_live(id) {
            return Ok(());
        }
        let paints = self.paints;
        let workspace = self.scene.layout().active_workspace();
        let Some(p) = self.prompt_mut() else {
            return Ok(());
        };
        let Some(choices) = p.choices.take() else {
            return Ok(());
        };
        p.pending = None;
        let command = crate::screenshot::action_text(answer).unwrap_or_default();
        let operation = command.strip_prefix(b"MORE ").unwrap_or(command);
        let Some(task) = &mut p.task else {
            return Ok(());
        };
        if !operation.starts_with(b"WEB ") {
            task.web_read = None;
        }
        if !operation.starts_with(b"KEYS ") {
            task.terminal_read = None;
        }
        let more = command.starts_with(b"MORE ");
        let look = command == b"LOOK";
        let result = if task.summarizing {
            p.finish(b"Terminal status changed. Ask again for details.");
            Ok(())
        } else if p.card.paused || choices.workspace != workspace || Instant::now() >= task.until {
            p.finish(b"Desktop changed or task expired.");
            Ok(())
        } else if (look && task.observed) || ((more || look) && !task.reserve_follow_up()) {
            p.finish(b"Screen unavailable or step limit reached.");
            Ok(())
        } else if look || command == b"MORE CONTINUE" {
            self.submit_prompt(look)
        } else {
            if more {
                let Ok(link) = crate::screenshot::Link::new(stream) else {
                    p.finish(b"Desktop connection lost.");
                    return Ok(());
                };
                task.follow_up = Some(link);
            }
            self.run_desktop_action(choices, answer)
        };
        if result.is_err() {
            if let Some(p) = self.prompt_mut().filter(|p| p.task.is_some()) {
                p.finish(b"Task stopped after a desktop error.");
            }
        }
        if self.desktop.prompt.is_none() && self.paints == paints {
            self.repaint();
        }
        result
    }
}
