//! Start ordering over both after= and requires= edges.

use crate::table::Unit;
use td_alloc::{push_in, with_capacity_in, Alloc, Error};
use td_svc_model::ordering::{resolve, Node, State};

#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// Declaration indices, directly usable by the supervisor.
    pub order: Vec<usize>,
    /// Unresolved units and their diagnostics. A forced console also
    /// appears at the end of the order (DESIGN.md I5).
    pub skipped: Vec<usize>,
    pub complaints: Vec<String>,
}

#[derive(Default)]
struct Edges<'a> {
    dependents: Vec<usize>,
    missing: Option<&'a str>,
}

/// Build the graph and its diagnostics before publishing either.
pub fn plan(units: &[Unit], admission: &Alloc) -> Result<Plan, Error> {
    let mut edges = with_capacity_in(admission, units.len())?;
    for _ in units {
        push_in(admission, &mut edges, Edges::default())?;
    }

    // Resolve each dependency once. A unit naming a missing prerequisite
    // has no incoming edges, even if some other prerequisites exist.
    let mut incoming = Vec::new();
    'unit: for (i, unit) in units.iter().enumerate() {
        incoming.clear();
        for dep in deps_of(unit) {
            let Some(index) = units.iter().position(|u| &u.name == dep) else {
                edges.get_mut(i).ok_or(Error)?.missing = Some(dep);
                continue 'unit;
            };
            push_in(admission, &mut incoming, index)?;
        }
        for &index in &incoming {
            push_in(
                admission,
                &mut edges.get_mut(index).ok_or(Error)?.dependents,
                i,
            )?;
        }
    }

    let mut nodes = with_capacity_in(admission, units.len())?;
    for edge in &edges {
        push_in(
            admission,
            &mut nodes,
            Node::new(&edge.dependents, edge.missing.is_some()),
        )?;
    }
    let mut order = with_capacity_in(admission, units.len())?;
    let mut result = Ok(());
    resolve(&mut nodes, |i| {
        if result.is_ok() {
            result = push_in(admission, &mut order, i);
        }
    });
    result?;

    // Preserve complaint order without sorting or copying unit names.
    // Consoles report their own reason last and still start.
    let mut skipped = Vec::new();
    let mut complaints = Vec::new();
    for console in [false, true] {
        for (i, (unit, node)) in units.iter().zip(&nodes).enumerate() {
            if unit.is_console() != console {
                continue;
            }
            let line = |reason: std::fmt::Arguments<'_>| {
                let name = &unit.name;
                if console {
                    td_alloc::format_in(
                        admission,
                        format_args!(
                            "{name}: {reason}, but it provides a console — starting it anyway, \
                             last, with its ordering ignored"
                        ),
                    )
                } else {
                    td_alloc::format_in(admission, format_args!("{name}: {reason}"))
                }
            };
            let diagnostic = match node.state() {
                State::Placed => continue,
                State::InCycle if console => line(format_args!("is in a dependency cycle")),
                State::InCycle => line(format_args!("in a dependency cycle")),
                State::Blocked => {
                    let on = blocker(i, units, &nodes);
                    let prefix = if console { "is " } else { "" };
                    line(format_args!("{prefix}blocked by '{on}'"))
                }
                State::Missing => {
                    let dep = edges.get(i).and_then(|edge| edge.missing).ok_or(Error)?;
                    let action = if console { "names" } else { "depends on" };
                    line(format_args!("{action} unknown unit '{dep}'"))
                }
            }
            .map_err(|_| Error)?;
            push_in(admission, &mut skipped, i)?;
            push_in(admission, &mut complaints, diagnostic)?;
            if console {
                push_in(admission, &mut order, i)?;
            }
        }
    }
    Ok(Plan {
        order,
        skipped,
        complaints,
    })
}

/// Everything a unit must start after. `requires=` is a strict dependency, so
/// it ORDERS as well as gating — rev 1 read only `after`, which let a unit with
/// `requires=dep` start while `dep` was still down.
fn deps_of(unit: &Unit) -> impl Iterator<Item = &String> {
    unit.after.iter().chain(unit.requires.iter())
}

/// Name one unplaced dependency, so the diagnostic points somewhere useful
/// rather than saying only "blocked".
fn blocker<'a>(i: usize, units: &'a [Unit], nodes: &[Node<'_>]) -> &'a str {
    let Some(unit) = units.get(i) else {
        return "?";
    };
    for dep in deps_of(unit) {
        let Some(d) = units.iter().position(|u| &u.name == dep) else {
            return dep;
        };
        if nodes.get(d).is_some_and(|n| n.state() != State::Placed) {
            return dep;
        }
    }
    "?"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{Kind, Unit};

    fn plan(units: &[Unit]) -> Plan {
        let admission = Alloc::UNLIMITED;
        super::plan(units, &admission).unwrap()
    }

    fn unit(name: &str, after: &[&str]) -> Unit {
        Unit {
            name: name.into(),
            kind: Kind::Oneshot,
            argv: vec!["/bin/true".into()],
            after: after.iter().map(|s| (*s).to_string()).collect(),
            ..Unit::default()
        }
    }

    #[test]
    fn refused_diagnostics_never_publish_a_partial_order() {
        let units = [
            console("tty", &["absent"]),
            unit("a", &["b"]),
            unit("b", &["a"]),
            unit("downstream", &["b"]),
            unit("up", &[]),
        ];
        let full = plan(&units);
        assert_eq!(full.order, [4, 0]);
        assert_eq!(full.skipped, [1, 2, 3, 0]);
        assert_eq!(full.complaints.last().unwrap(), "tty: names unknown unit 'absent', but it provides a console — starting it anyway, last, with its ordering ignored");
        let mut complete = false;
        for attempts in 0..128 {
            match super::plan(&units, &Alloc::new(attempts)) {
                Err(Error) => continue,
                Ok(result) => {
                    assert!(attempts > 0);
                    assert_eq!(result, full);
                    complete = true;
                    break;
                }
            }
        }
        assert!(complete);
        assert_eq!(plan(&units), full);
    }

    #[test]
    fn independent_units_keep_declaration_order() {
        let p = plan(&[unit("a", &[]), unit("b", &[]), unit("c", &[])]);
        assert_eq!(p.order, [0, 1, 2]);
        assert!(p.skipped.is_empty());
    }

    #[test]
    fn a_dependency_starts_before_its_dependent() {
        let p = plan(&[
            unit("sshd", &["netup"]),
            unit("netup", &["rootcheck"]),
            unit("rootcheck", &[]),
        ]);
        assert_eq!(p.order, [2, 1, 0]);
    }

    /// The image's real chain, which the cutover has to preserve.
    #[test]
    fn the_shipped_boot_chain_orders_correctly() {
        let units = [
            unit("hostname", &[]),
            unit("td-firstboot", &[]),
            unit("rootcheck", &["td-firstboot"]),
            unit("netup", &["rootcheck"]),
            unit("bootsuccess", &["netup"]),
            unit("sshd", &["netup", "td-firstboot"]),
            unit("greeter", &["netup"]),
        ];
        let p = plan(&units);
        assert!(p.skipped.is_empty());
        let at = |n: &str| p.order.iter().position(|&x| units[x].name == n).unwrap();
        assert!(at("td-firstboot") < at("rootcheck"));
        assert!(at("rootcheck") < at("netup"));
        assert!(at("netup") < at("sshd"));
        assert!(at("netup") < at("greeter"));
        assert!(at("td-firstboot") < at("sshd"));
    }

    /// A cycle must not take its downstream down as "also a cycle" — the
    /// distinction is the whole reason Kahn's residual is not reported raw.
    #[test]
    fn a_cycle_is_reported_separately_from_what_it_blocks() {
        let p = plan(&[
            unit("a", &["b"]),
            unit("b", &["a"]),
            unit("downstream", &["a"]),
            unit("fine", &[]),
        ]);
        assert_eq!(p.order, [3]);
        assert_eq!(p.skipped, [0, 1, 2]);
        assert_eq!(
            p.complaints,
            [
                "a: in a dependency cycle",
                "b: in a dependency cycle",
                "downstream: blocked by 'a'"
            ]
        );
    }

    #[test]
    fn a_self_dependency_is_a_cycle() {
        let p = plan(&[unit("a", &["a"]), unit("b", &[])]);
        assert_eq!(p.order, [1]);
        assert_eq!(p.skipped, [0]);
        assert_eq!(p.complaints, ["a: in a dependency cycle"]);
    }

    #[test]
    fn an_unknown_dependency_names_itself_and_blocks_only_its_dependents() {
        let p = plan(&[unit("a", &["nope"]), unit("b", &["a"]), unit("c", &[])]);
        assert_eq!(p.order, [2]);
        assert_eq!(p.skipped, [0, 1]);
        assert_eq!(
            p.complaints,
            ["a: depends on unknown unit 'nope'", "b: blocked by 'a'"]
        );
    }

    /// Determinism: the same table must always yield the same plan, or the
    /// `check` output a human reviews is not reviewable.
    #[test]
    fn the_plan_is_a_pure_function_of_the_table() {
        let units = [
            unit("z", &["m"]),
            unit("m", &[]),
            unit("a", &["m"]),
            unit("q", &[]),
        ];
        let first = plan(&units);
        for _ in 0..8 {
            assert_eq!(plan(&units), first);
        }
        // Declaration order is the tie-break, applied on every pass: once `m`
        // releases `z`, `z` (declared first) precedes both `a` and `q`.
        assert_eq!(first.order, [1, 0, 2, 3]);
    }

    fn console(name: &str, after: &[&str]) -> Unit {
        Unit {
            tty: Some("ttyS0".into()),
            kind: Kind::Daemon,
            ..unit(name, after)
        }
    }

    /// DESIGN.md I5. A typo in an UNRELATED stanza must not delete the console:
    /// the greeter's dependency is unstartable, and the greeter starts anyway.
    #[test]
    fn a_console_unit_starts_even_when_its_dependency_does_not_exist() {
        let p = plan(&[
            unit("netup", &["nosuchunit"]),
            console("greeter", &["netup"]),
        ]);
        assert_eq!(p.order, [1]);
        assert!(p
            .complaints
            .iter()
            .any(|c| c.contains("greeter") && c.contains("starting it anyway")));
    }

    /// ...and not by a cycle two hops upstream either.
    #[test]
    fn a_console_unit_starts_even_when_a_cycle_blocks_it() {
        let p = plan(&[
            unit("a", &["b"]),
            unit("b", &["a"]),
            console("greeter", &["a"]),
        ]);
        assert_eq!(p.order, [2]);
    }

    /// A console unit in a cycle ITSELF still starts — I5 has no exceptions.
    #[test]
    fn a_console_unit_inside_a_cycle_still_starts() {
        let p = plan(&[console("greeter", &["x"]), unit("x", &["greeter"])]);
        assert_eq!(p.order, [0]);
    }

    /// It starts LAST, so whatever ordering IS satisfiable happens first.
    #[test]
    fn a_forced_console_starts_after_everything_startable() {
        let p = plan(&[
            console("greeter", &["ghost"]),
            unit("a", &[]),
            unit("b", &["a"]),
        ]);
        assert_eq!(p.order, [1, 2, 0]);
    }

    /// `requires=` is a dependency, so it ORDERS as well as gating. Reading only
    /// `after` let a unit with `requires=dep` start while dep was still down.
    #[test]
    fn a_strict_dependency_orders_its_dependent() {
        let mut svc = unit("svc", &[]);
        svc.requires = vec!["dep".into()];
        let p = plan(&[svc, unit("dep", &[])]);
        assert_eq!(p.order, [1, 0]);
    }

    #[test]
    fn an_unknown_strict_dependency_is_caught_like_an_unknown_ordering_one() {
        let mut svc = unit("svc", &[]);
        svc.requires = vec!["ghost".into()];
        let p = plan(&[svc]);
        assert!(p.order.is_empty());
        assert_eq!(p.skipped, [0]);
        assert_eq!(p.complaints, ["svc: depends on unknown unit 'ghost'"]);
    }

    #[test]
    fn an_empty_table_plans_nothing_without_complaint() {
        let p = plan(&[]);
        assert!(p.order.is_empty());
        assert!(p.skipped.is_empty());
    }
}
