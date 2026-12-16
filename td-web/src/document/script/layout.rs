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
    fonts: Option<&'a FontData>,
    want: Want,
    scroll: (f64, f64),
    previous: Option<&'a Tree>,
    pictures: Option<&'a td_page::inline::Set>,
    page_fonts: Option<&'a BudgetShared<td_page::faces::PageFonts>>,
    sheets: Option<&'a BudgetShared<Sheets>>,
    version: Option<LayoutVersion>,
    cached: Option<BudgetShared<Laid>>,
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
            fonts,
            want,
            scroll: (0.0, 0.0),
            previous: None,
            pictures: None,
            page_fonts: None,
            sheets: None,
            version: None,
            cached: None,
        }
    }

    pub(super) fn for_task(task: &'a Task) -> Self {
        Self {
            previous: Some(&task.previous),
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

    fn build(
        &self,
        view: LayoutSource<'_>,
        call: &mut Binding<'_>,
        stopped: &AtomicBool,
        expired: impl Fn() -> bool,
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
        // The private layout needs intrinsic sizes only.
        let tree = project(
            document,
            self.page,
            None,
            |id| view.control(id),
            |id| {
                if stopped.load(Ordering::SeqCst) {
                    return None;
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
        let same = self
            .previous
            .is_some_and(|old| Sheets::same_sources(old, &tree));
        let sheets = self.sheets.filter(|_| same).map(|s| s.as_ref());
        let pictures = self
            .pictures
            .filter(|_| self.previous.is_some_and(|old| old.same_images(&tree)));
        let mut measure = measure_for(self.fonts, self.want, self.page);
        if self.want.styles && same {
            measure.set_fonts(self.page_fonts.map(BudgetShared::try_clone).transpose()?);
        }
        let laid = pipeline::measure_layout(
            &tree,
            self.input_bytes,
            sheets,
            self.want,
            &mut measure,
            stopped,
            self.page,
            &expired,
            pictures,
        )
        .map_err(|why| match why {
            pipeline::Refusal::Cancelled if expired() => Termination::Deadline,
            pipeline::Refusal::Cancelled => Termination::Cancelled,
            pipeline::Refusal::Limit(_) => Termination::OutOfMemory,
        })?;
        call.charge(u32::try_from(laid.lines().len()).unwrap_or(u32::MAX));
        Ok(laid)
    }
}

fn check(epoch: Instant, deadline: u64, stopped: &AtomicBool) -> Result<(), Termination> {
    if stopped.load(Ordering::SeqCst) {
        Err(Termination::Cancelled)
    } else if elapsed(epoch) >= deadline {
        Err(Termination::Deadline)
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
        check(self.epoch, self.deadline, self.stopped)?;
        let layout = self.layout.as_mut().ok_or(td_js::Fault::Corrupt)?;
        let version = view.version();
        if version.is_none() || layout.version != version {
            layout.version = None;
            layout.cached = None;
            layout.cached = Some(layout.build(view, call, self.stopped, || {
                elapsed(self.epoch) >= self.deadline
            })?);
            layout.version = version;
            check(self.epoch, self.deadline, self.stopped)?;
        }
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

    fn geometry(
        &mut self,
        view: LayoutSource<'_>,
        node: NodeId,
        call: &mut Binding<'_>,
    ) -> Result<Geometry, Termination> {
        let scroll = self.layout.as_ref().ok_or(td_js::Fault::Corrupt)?.scroll;
        let (epoch, deadline, stopped) = (self.epoch, self.deadline, self.stopped);
        let laid = self.measure(view, call)?;
        let mut visit = || {
            call.charge(1);
            check(epoch, deadline, stopped)
        };
        let bounds = laid.client_box(node, scroll, &mut visit)?;
        let (client_width, client_height) =
            if laid.geometry_of(node).is_some() && viewport(laid.tree().document(), node, visit)? {
                (laid.want.width, laid.want.height)
            } else {
                (bounds.client_width, bounds.client_height)
            };
        Ok(Geometry {
            x: bounds.border.x,
            y: bounds.border.y,
            width: bounds.border.width,
            height: bounds.border.height,
            client_width,
            client_height,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_page::controls::Public;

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
        let mut host = Clock::new(Instant::now(), &stopped);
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
}
