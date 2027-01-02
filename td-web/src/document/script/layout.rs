//! One render task owns the live document's private layout cache. The
//! displayed snapshot stays unchanged until the whole task succeeds.
use super::*;
use td_html::document::{Namespace, QuirksMode};
use td_js::Termination;
use td_js_web::{Geometry, LayoutSource, LayoutVersion, PageHost};
use td_page::page::Laid;
use td_ui::prose::FontData;

pub(in crate::document) struct Layout<'a> {
    pub(super) page: &'a Budget,
    input_bytes: usize,
    retained: usize,
    fonts: Option<&'a FontData>,
    want: Want,
    scroll: (f64, f64),
    offsets: &'a [td_page::page::BoxPosition],
    scrolled: Option<Laid>,
    previous: Option<&'a Tree>,
    refit: Option<&'a BudgetShared<Laid>>,
    pictures: Option<&'a td_page::inline::Set>,
    page_fonts: Option<&'a BudgetShared<td_page::faces::PageFonts>>,
    sheets: Option<&'a BudgetShared<Sheets>>,
    version: Option<LayoutVersion>,
    /// Last version checked for private box reads only.
    boxes: Option<LayoutVersion>,
    fixed_pictures: bool,
    cached: Option<BudgetShared<Laid>>,
    publishable: Option<BudgetShared<Tree>>,
}

impl<'a> Layout<'a> {
    pub(in crate::document) fn startup(
        page: &'a Budget,
        input_bytes: usize,
        fonts: Option<&'a FontData>,
        want: Want,
    ) -> Self {
        Self {
            page,
            input_bytes,
            retained: 0,
            fonts,
            want,
            scroll: (0.0, 0.0),
            offsets: &[],
            scrolled: None,
            previous: None,
            refit: None,
            pictures: None,
            page_fonts: None,
            sheets: None,
            version: None,
            boxes: None,
            fixed_pictures: true,
            cached: None,
            publishable: None,
        }
    }

    pub(super) fn for_task(task: &'a Task) -> Self {
        Self {
            offsets: task.offsets.as_deref().unwrap_or_default(),
            previous: Some(&task.previous),
            retained: task.retained,
            refit: task.refit.as_ref().map(|(old, _)| old),
            pictures: task.pictures.as_ref(),
            page_fonts: task.page_fonts.as_ref(),
            sheets: task.sheets.as_ref(),
            scroll: task.scroll,
            ..Self::startup(
                &task.page,
                task.markup.len(),
                task.fonts.as_ref().as_ref(),
                task.want,
            )
        }
    }

    /// The first sample may read the exact clean display. A later edit
    /// in the same task invalidates the cache before the next read.
    pub(super) fn use_published(&mut self, clean: Option<LayoutVersion>) {
        if let Some(old) = self
            .refit
            .filter(|old| clean.is_some() && old.can_refresh_text())
        {
            if let Ok(laid) = old.try_clone() {
                self.cached = Some(laid);
                self.version = clean;
                self.boxes = clean;
                self.fixed_pictures = self.pictures.is_none();
            }
        }
    }

    fn build(
        &mut self,
        view: LayoutSource<'_>,
        call: &mut Binding<'_>,
        stopped: &AtomicBool,
    ) -> Result<BudgetShared<Laid>, Termination> {
        let document = match self.previous {
            Some(old) => {
                let previous = old.document();
                view.snapshot_over(previous.budget(), Some(previous))
            }
            None => {
                let memory = self
                    .page
                    .child(MAX_TREE_BYTES.saturating_add(Budget::metadata_bytes()))?;
                view.snapshot_over(&memory, None)
            }
        }
        .map_err(|_| Termination::OutOfMemory)?;
        call.charge(u32::try_from(document.len()).unwrap_or(u32::MAX));
        // A candidate for publication needs the same immutable pixels
        // as the final snapshot. Startup measurements need only sizes.
        let display = self.previous.is_some() && self.want.styles;
        let tree = project(
            document,
            self.page,
            self.previous,
            view.base()?,
            |id| Some((super::public(view.control(id)?), view.edited_text(id))),
            |id| {
                if stopped.load(Ordering::SeqCst) {
                    return None;
                }
                if display {
                    // Up to 128 live contexts can be searched.
                    call.charge(128);
                    let bitmap = view.canvas(id)?;
                    call.charge(u32::try_from(bitmap.rgba.len() / 4).unwrap_or(u32::MAX));
                    return Some(td_page::canvas::Canvas {
                        width: bitmap.width,
                        height: bitmap.height,
                        revision: bitmap.revision,
                        rgba: bitmap.rgba,
                    });
                }
                call.charge(1);
                let (width, height) = view.canvas_size(id)?;
                Some(td_page::canvas::Canvas {
                    width,
                    height,
                    revision: 0,
                    rgba: &[],
                })
            },
        )
        .ok_or_else(|| {
            if stopped.load(Ordering::SeqCst) {
                Termination::Cancelled
            } else {
                Termination::OutOfMemory
            }
        })?;
        let preserved = self
            .previous
            .is_some_and(|old| Sheets::preserves_sources(old, &tree));
        let same = preserved
            && self
                .previous
                .is_some_and(|old| old.sheets().len() == tree.sheets().len());
        let sheets = self.sheets.filter(|_| preserved).map(|s| s.as_ref());
        let same_images = self.previous.is_some_and(|old| old.same_images(&tree));
        // Edits within a drawing can change same_images even though the
        // HTML boxes are unaltered. Keep the choice of intrinsic sizes
        // fixed across reuse. An unequal root list stays unequal.
        self.fixed_pictures = self.pictures.is_none()
            || self.previous.is_none_or(|old| {
                old.all_pictures() != tree.all_pictures()
                    || !old.all_pictures().iter().any(|&id| old.listed_drawing(id))
            });
        let pictures = self.pictures.filter(|_| same_images);
        let mut measure = measure_for(self.fonts, self.want, self.page);
        if self.want.styles && same {
            measure.set_fonts(self.page_fonts.map(BudgetShared::try_clone).transpose()?);
        }
        let refreshed = self
            .refit
            .filter(|_| same && same_images && pictures.is_none())
            .and_then(|old| {
                pipeline::text_layout(old, &tree, &mut measure, stopped)
                    .ok()
                    .flatten()
            });
        check(stopped)?;
        let laid = if let Some(laid) = refreshed {
            laid
        } else {
            pipeline::measure_beside(
                &tree,
                self.input_bytes,
                self.retained,
                sheets,
                self.want,
                &mut measure,
                stopped,
                self.page,
                || false,
                pictures,
            )
            .map_err(|why| match why {
                pipeline::Refusal::Cancelled => Termination::Cancelled,
                pipeline::Refusal::Limit(_) => Termination::OutOfMemory,
            })?
        };
        call.charge(u32::try_from(laid.lines().len()).unwrap_or(u32::MAX));
        if display && same && same_images {
            self.publishable = Some(tree);
        }
        Ok(laid)
    }

    pub(super) fn measured_page(
        self,
        version: LayoutVersion,
        markup: &BudgetShared<BudgetString>,
        stopped: &AtomicBool,
    ) -> Option<Page> {
        if self.version != Some(version) || markup.len() != self.input_bytes {
            return None;
        }
        let laid = self.cached?;
        if laid.want != self.want {
            return None;
        }
        pipeline::measured_page(
            self.publishable?,
            laid,
            Some(markup.try_clone().ok()?),
            self.sheets.map(BudgetShared::try_clone).transpose().ok()?,
            stopped,
        )
        .ok()
    }
}

fn check(stopped: &AtomicBool) -> Result<(), Termination> {
    if stopped.load(Ordering::SeqCst) {
        Err(Termination::Cancelled)
    } else {
        Ok(())
    }
}

impl Clock<'_> {
    fn measure(
        &mut self,
        view: LayoutSource<'_>,
        call: &mut Binding<'_>,
    ) -> Result<&Laid, Termination> {
        check(self.stopped)?;
        let layout = self.layout.as_mut().ok_or(td_js::Fault::Corrupt)?;
        let version = view.version();
        let reuse = layout.boxes.is_some_and(|old| {
            Some(old) == version || (layout.fixed_pictures && view.same_boxes(old, call))
        });
        if !reuse {
            layout.boxes = None;
            layout.version = None;
            layout.scrolled = None;
            layout.cached = None;
            layout.publishable = None;
            layout.cached = Some(layout.build(view, call, self.stopped)?);
            layout.version = version;
        }
        layout.boxes = version;
        check(self.stopped)?;
        layout
            .cached
            .as_deref()
            .ok_or(Termination::Fault(td_js::Fault::Corrupt))
    }
}

// In quirks mode the body takes the root element's client dimensions.
fn viewport(
    doc: &Document,
    id: NodeId,
    mut visit: impl FnMut() -> Result<(), Termination>,
) -> Result<bool, Termination> {
    let is = |n, name| {
        doc.node(n)
            .and_then(|n| n.element())
            .is_some_and(|e| e.namespace == Namespace::Html && e.name.as_str() == name)
    };
    let parent = |n| doc.node(n).and_then(|n| n.parent());
    let root = |n| is(n, "html") && parent(n) == Some(doc.root());
    if doc.quirks_mode() != QuirksMode::Quirks {
        return Ok(root(id));
    }
    if is(id, "body") {
        if let Some(html) = parent(id).filter(|&p| root(p)) {
            for (child, _) in doc.children(html) {
                visit()?;
                if is(child, "body") || is(child, "frameset") {
                    return Ok(child == id);
                }
            }
        }
    }
    Ok(false)
}

impl PageHost for Clock<'_> {
    fn window_state(&self) -> td_js_web::WindowState {
        self.window
    }

    fn long_address(&mut self, length: td_js_web::address::Length) {
        if let Some(tally) = self.tally {
            tally.scripts().long_address(length);
        }
    }

    fn scripts(&mut self, step: td_js_web::script::Step) {
        if let Some(tally) = self.tally {
            tally.scripts().step(step);
        }
    }

    fn left_out(&mut self, why: td_js_web::script::LeftOut, source: Option<&td_url::Url>) {
        if let Some(tally) = self.tally {
            tally.leave(why.into(), 1, source.map(td_url::Url::origin));
        }
    }

    fn user_agent(&self) -> &'static str {
        crate::fetch::USER_AGENT
    }

    fn fill_random(&mut self, bytes: &mut [u8]) -> bool {
        !self.cancelled() && td_primitives::random::fill(bytes).is_ok()
    }

    fn databases(&self) -> Option<&dyn td_js_web::Databases> {
        self.disk.as_ref().map(|d| d as &dyn td_js_web::Databases)
    }
    fn task_phase(&mut self, phase: td_js_web::TaskPhase) {
        self.activity.phase(phase);
    }

    fn has_history(&self) -> bool {
        self.history
    }
    fn initial_fragment(&self) -> Option<&str> {
        self.fragment
    }
    fn has_canvas(&self) -> bool {
        true
    }

    fn has_computed_style(&self) -> bool {
        self.has_geometry()
    }

    fn computed_style(
        &mut self,
        view: LayoutSource<'_>,
        node: NodeId,
        call: &mut Binding<'_>,
    ) -> Result<Option<td_js_web::ResolvedStyle<'_>>, Termination> {
        use td_css::{ComputedValue, Property};
        if !view.may_project(node, call) {
            return Ok(None);
        }
        let laid = self.measure(view, call)?;
        let styled = laid.styled();
        let Some(at) = styled.box_of(node) else {
            return Ok(None);
        };
        let Some(style) = styled
            .node_of(at)
            .filter(|b| b.pseudo.is_none())
            .and_then(|b| styled.style(b.style))
        else {
            return Ok(None);
        };
        let mut resolved = td_js_web::ResolvedStyle {
            style,
            size: None,
            padding: None,
            margin: None,
        };
        if let Some(boxes) = laid.geometry_of(node).and_then(|at| laid.geometry(at)) {
            let size = match style.get(Property::BoxSizing) {
                Some(ComputedValue::Keyword("border-box")) => boxes.border,
                _ => boxes.content,
            };
            let p = boxes.padding;
            let m = boxes.margin;
            resolved.size = Some((size.width, size.height));
            use td_layout::TableRole;
            // Tables lay out inapplicable edges as zero.
            // Leave their declarations at their computed values.
            let role = styled.table_role(at);
            match role {
                None | Some(TableRole::Table | TableRole::Caption) => {
                    resolved.margin = Some([m.top, m.right, m.bottom, m.left]);
                    if role != Some(TableRole::Table)
                        || !matches!(
                            style.get(Property::BorderCollapse),
                            Some(ComputedValue::Keyword("collapse"))
                        )
                    {
                        resolved.padding = Some([p.top, p.right, p.bottom, p.left]);
                    }
                }
                Some(TableRole::Cell) => {
                    resolved.padding = Some([p.top, p.right, p.bottom, p.left])
                }
                Some(_) => {}
            }
        }
        Ok(Some(resolved))
    }

    fn has_geometry(&self) -> bool {
        self.layout.is_some()
    }

    fn viewport(&self) -> Option<td_css::conditions::Environment> {
        self.layout.as_ref().map(|layout| layout.want.environment())
    }

    fn geometry(
        &mut self,
        view: LayoutSource<'_>,
        node: NodeId,
        call: &mut Binding<'_>,
    ) -> Result<Geometry, Termination> {
        let layout = self.layout.as_ref().ok_or(td_js::Fault::Corrupt)?;
        if !view.may_project(node, call) {
            return Ok(Geometry {
                viewport_width: layout.want.width,
                viewport_height: layout.want.height,
                ..Geometry::default()
            });
        }
        let scroll = layout.scroll;
        let stopped = self.stopped;
        self.measure(view, call)?;
        let layout = self.layout.as_mut().ok_or(td_js::Fault::Corrupt)?;
        if layout.scrolled.is_none() {
            let source = layout.cached.as_deref().ok_or(td_js::Fault::Corrupt)?;
            call.charge(
                u32::try_from(
                    source
                        .layout
                        .boxes
                        .len()
                        .saturating_add(source.lines().len())
                        .saturating_add(layout.offsets.len()),
                )
                .unwrap_or(u32::MAX),
            );
            let mut shown = source
                .with_box_scrolling(layout.page, layout.offsets, Some(stopped))
                .map_err(|why| match why {
                    td_layout::Error::Cancelled => Termination::Cancelled,
                    _ => Termination::OutOfMemory,
                })?;
            shown.scroll_viewport(scroll);
            layout.scrolled = Some(shown);
        }
        let laid = layout.scrolled.as_ref().ok_or(td_js::Fault::Corrupt)?;
        let mut visit = || {
            call.charge(1);
            check(stopped)
        };
        let bounds = laid.client_box(node, scroll, &mut visit)?;
        let (client_width, client_height) = if laid.geometry_of(node).is_some()
            && viewport(laid.tree().document(), node, &mut visit)?
        {
            (laid.want.width, laid.want.height)
        } else {
            (bounds.client_width, bounds.client_height)
        };
        let mut result = Geometry {
            x: bounds.border.x,
            y: bounds.border.y,
            width: bounds.border.width,
            height: bounds.border.height,
            client_width,
            client_height,
            viewport_width: laid.want.width,
            viewport_height: laid.want.height,
            ..Geometry::default()
        };
        if let Some((position, range)) = laid.element_scroll(node) {
            result.scroll_left = position.x;
            result.scroll_top = position.y;
            result.scroll_width = range.port.width + range.x.unwrap_or_default();
            result.scroll_height = range.port.height + range.y.unwrap_or_default();
        }
        let (mut l, mut t, mut r, mut b) = (
            result.x,
            result.y,
            result.x + result.width,
            result.y + result.height,
        );
        if let Some((at, g)) = laid
            .geometry_of(node)
            .and_then(|at| laid.geometry(at).map(|g| (at, g)))
        {
            result.content_x = g.padding.left;
            result.content_y = g.padding.top;
            result.content_width = g.content.width;
            result.content_height = g.content.height;
            let [left, top, right, bottom] = laid.outer_edges(at, visit)?;
            let (sx, sy) = if laid.pinned(at) { (0., 0.) } else { scroll };
            l = l.max(left - sx);
            t = t.max(top - sy);
            r = r.min(right - sx);
            b = b.min(bottom - sy);
        } else if result.width == 0. && result.height == 0. {
            return Ok(result);
        }
        result.visible = Some([l, t, r, b]);
        Ok(result)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_page::controls::Public;

    #[test]
    fn excluded_nodes_need_no_private_layout_for_style_or_geometry() {
        let markup = r#"<svg id=chart><svg></svg></svg><script>
            const chart=document.getElementById("chart");
            const label=document.createElementNS("http://www.w3.org/2000/svg","text");
            chart.appendChild(label);
            const outside=document.createElement("div");
            for(const node of [label,chart.firstChild,outside]){
                node.textContent="label";
                if(node.offsetWidth || node.getBoundingClientRect().height ||
                   getComputedStyle(node).width!=="")throw 1;
            }
        </script>"#;
        let page = Budget::new(128 << 20).unwrap();
        let script = page.child(SCRIPT).unwrap();
        let stopped = AtomicBool::new(false);
        let activity = Activity::new(Instant::now());
        let mut host = Clock::new(Instant::now(), &stopped, &activity);
        host.layout = Some(Layout::startup(
            &page,
            markup.len(),
            None,
            crate::made::WANT,
        ));
        let options = EngineOptions {
            hash_key: [1, 2],
            stress: false,
            verify: false,
            print: false,
        };
        let session = Session::load(markup, &script, options, &mut host)
            .unwrap()
            .unwrap();
        assert_eq!(session.errors(), 0);
        assert!(host.layout.as_ref().unwrap().cached.is_none());
    }

    #[test]
    fn control_edits_invalidate_the_private_projection() {
        let markup = "<input id=q><input type=checkbox id=c><script>
            const q=document.getElementById('q'),c=document.getElementById('c');
            q.offsetWidth;
            q.value='edited';
            q.offsetWidth;
            c.checked=true;
            c.offsetWidth;
        </script>";
        let page = Budget::new(128 << 20).unwrap();
        let script = page.child(SCRIPT).unwrap();
        let stopped = AtomicBool::new(false);
        let activity = Activity::new(Instant::now());
        let mut host = Clock::new(Instant::now(), &stopped, &activity);
        host.layout = Some(Layout::startup(
            &page,
            markup.len(),
            None,
            crate::made::WANT,
        ));
        let options = EngineOptions {
            hash_key: [1, 2],
            stress: false,
            verify: false,
            print: false,
        };
        let session = Session::load(markup, &script, options, &mut host)
            .unwrap()
            .unwrap();
        assert_eq!(session.errors(), 0);
        let layout = host.layout.as_ref().unwrap();
        let tree = layout.cached.as_ref().unwrap().tree();
        assert_eq!(
            tree.public(tree.target("q").unwrap()),
            Some(Public::Text("edited"))
        );
        assert_eq!(
            tree.public(tree.target("c").unwrap()),
            Some(Public::Checkbox(true))
        );
        assert!(session.dirty());
    }
    fn eligible(before: &str, after: &str, styles: bool, cancel: bool) -> bool {
        measured(before, after, styles, cancel).1
    }

    // Whether the tree matches exactly and whether it was publishable.
    fn measured(before: &str, after: &str, styles: bool, cancel: bool) -> (bool, bool) {
        measure_with_pictures(before, after, styles, cancel, None)
    }

    fn measure_with_pictures(
        before: &str,
        after: &str,
        styles: bool,
        cancel: bool,
        settled: Option<&str>,
    ) -> (bool, bool) {
        let extra = settled.unwrap_or_default();
        let source = format!(
            r#"<style id=s>p{{color:red}}</style><p id=x>old</p><input id=q><img id=i src=pic>{extra}<canvas id=c width=4 height=4></canvas><script>
        const x=document.getElementById('x'), q=document.getElementById('q');
        x.textContent='new'; {before}
        x.offsetWidth;
        {after}
        </script>"#
        );
        let page = Budget::new(128 << 20).unwrap();
        let script = page.child(SCRIPT).unwrap();
        let previous = td_html::document::parse(&source).unwrap();
        let previous = Tree::from_snapshot_with_edits(previous, &page, None, |_| None).unwrap();
        let pictures = settled.map(|_| {
            td_page::inline::Set::new(td_alloc::BudgetVec::new(&page).unwrap(), &page, 1 << 24)
                .unwrap()
        });
        let markup = BudgetShared::new(&page, BudgetString::copy(&page, &source).unwrap()).unwrap();
        let stopped = AtomicBool::new(false);
        let activity = Activity::new(Instant::now());
        let mut host = Clock::new(Instant::now(), &stopped, &activity);
        let want = Want {
            styles,
            ..crate::made::WANT
        };
        let mut layout = Layout::startup(&page, source.len(), None, want);
        layout.previous = Some(&previous);
        layout.pictures = pictures.as_ref();
        host.layout = Some(layout);
        let options = EngineOptions {
            hash_key: [2, 3],
            stress: false,
            verify: false,
            print: false,
        };
        let mut session = Session::load(&source, &script, options, &mut host)
            .unwrap()
            .unwrap();
        assert_eq!(session.errors(), 0, "{before} ; {after}");
        let layout = host.layout.take().unwrap();
        let current = session.layout_version().unwrap();
        let measured = layout.version.unwrap();
        let cached = layout.cached.as_ref().unwrap().try_clone().unwrap();
        stopped.store(cancel, Ordering::SeqCst);
        if let Some(page) = layout.measured_page(current, &markup, &stopped) {
            assert!(BudgetShared::ptr_eq(page.laid.as_ref().unwrap(), &cached));
            assert!(session.acknowledge_layout(measured));
            assert!(!session.acknowledge_layout(measured));
            assert!(!session.dirty());
            return (true, true);
        }
        if measured != current {
            assert!(!session.acknowledge_layout(measured));
        }
        assert!(session.dirty());
        (measured == current, false)
    }

    #[test]
    fn settled_sizes_require_remeasuring_drawings_past_the_mail_prefix() {
        let pictures = format!(
            "{}<svg><g><rect id=bar></rect></g></svg>",
            "<img src=a>".repeat(td_page::inline::MAX_PICTURES)
        );
        let edit = "document.getElementById('bar').setAttribute('fill','red'); x.offsetWidth;";
        assert!(measure_with_pictures("", edit, true, false, Some(&pictures)).0);
    }

    #[test]
    fn svg_ink_edits_reuse_boxes_without_publishing_stale_pixels() {
        let before = r#"const make=n=>document.createElementNS("http://www.w3.org/2000/svg",n);
          const svg=make("svg"),group=make("g"),bar=make("rect");
          document.body.appendChild(svg);
          svg.appendChild(group);group.appendChild(bar);
          svg.style.width="100px";
          if(svg.offsetWidth!==100)throw 1;"#;
        for edit in [
            "bar.setAttribute('fill','red');",
            "bar.textContent='new';",
            "const frag=document.createDocumentFragment(),fresh=document.createElement('div');frag.appendChild(fresh);fresh.textContent='inert';if(fresh.offsetWidth)throw 5;",
            "bar.textContent='x';bar.textContent='';bar.textContent='z';",
            "bar.textContent='x';bar.firstChild.data='changed';",
            "const text=make('text');svg.appendChild(text);text.textContent='new';",
            "const next=make('g');svg.appendChild(next);group.remove();",
            "const aside=make('rect');aside.setAttribute('height','10');",
        ] {
            let after = format!(
                "{edit} if(svg.offsetWidth!==100 || getComputedStyle(svg).width!=='100px')throw 2;"
            );
            assert_eq!(
                measured(before, &after, true, false),
                (false, false),
                "{edit}"
            );
        }
        for edit in [
            "group.remove();",
            "const box=document.createElement('div');document.body.appendChild(box);const root=box.attachShadow({mode:'open'}); svg.offsetWidth;root.appendChild(document.createElement('b'));",
            "svg.appendChild(document.createTextNode('direct'));",
            "svg.appendChild(document.createTextNode('a'));svg.offsetWidth;svg.lastChild.data='b';",
            "document.getElementById('c').getContext('2d').fillRect(0,0,4,4);",
            "svg.insertBefore(make('g'),group);svg.replaceChildren();",
            "const shadow=document.createElement('div');document.body.appendChild(shadow);x.offsetWidth;shadow.attachShadow({mode:'open'});",
            "svg.textContent='abc';",
            "svg.setAttribute('class','foo');",
            "svg.style.width='20px'; if(svg.offsetWidth!==20)throw 3;",
            "x.style.width='27px'; if(x.offsetWidth!==27)throw 4;",
            "x.appendChild(bar);",
            "q.value='updated';",
            "bar.setAttribute('fill','blue'); svg.offsetWidth; x.textContent='change';",
        ] {
            let after = format!("{edit} x.offsetWidth;");
            assert!(measured(before, &after, true, false).0, "{edit}");
        }
    }

    #[test]
    fn publish_only_a_matching_complete_measurement() {
        assert!(eligible("", "", true, false));
        assert_eq!(
            measured(
                "",
                "const loose=document.createElement('p');loose.id='new';x.offsetWidth;",
                true,
                false
            ),
            (false, false)
        );
        assert!(!eligible("", "", false, false));
        assert!(!eligible("", "", true, true));
        for edit in [
            "x.textContent='after';",
            "q.value='edited';",
            "document.createElement('p');",
            "queueMicrotask(()=>x.style.width='100px');",
        ] {
            assert!(!eligible("", edit, true, false), "{edit}");
        }
        let draw = "document.getElementById('c').getContext('2d').fillRect(0,0,4,4);";
        assert!(eligible(draw, "", true, false));
        assert!(!eligible("", draw, true, false));
        for edit in [
            "document.getElementById('i').remove();",
            "document.getElementById('s').textContent='p{color:blue}';",
        ] {
            assert!(!eligible(edit, "", true, false), "{edit}");
        }
    }
}
