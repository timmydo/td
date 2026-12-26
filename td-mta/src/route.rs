//! The name under which outbound mail queues; worker ownership requires
//! fresh policy fences.
use crate::config::{outbound::Relay, values};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Name,
    Capacity,
}

/// A route survives a change of the smart host: what is queued goes to
/// the one that is set when its turn comes.
#[derive(Clone, Eq, PartialEq)]
pub struct Route {
    name: String,
}
impl std::fmt::Debug for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Route(<redacted>)")
    }
}
impl Route {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub(crate) fn from_relay(
        admission: &(impl td_alloc::Reservations + ?Sized),
        profile: &str,
        relay: Relay<'_>,
    ) -> Result<Self, Error> {
        let name = relay.route.unwrap_or(profile);
        values::profile_name(name).map_err(|_| Error::Name)?;
        let name = td_alloc::string_in(admission, name).map_err(|_| Error::Capacity)?;
        Ok(Self { name })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config::{outbound::Transport, syntax::Location};
    #[test]
    fn a_route_is_named_by_the_relay_or_else_by_the_profile() {
        let admission = td_alloc::Alloc::UNLIMITED;
        let relay = |route| Relay {
            route,
            location: Location {
                line: std::num::NonZeroU32::new(1).unwrap(),
                column: 1,
            },
            host: "relay.example.test",
            port: 465,
            transport: Transport::ImplicitTls,
            username: "user",
            password_file: "/material/one",
            ca_file: None,
        };
        let route = |name| Route::from_relay(&admission, "desktop", relay(name));
        let named = route(Some("personal")).unwrap();
        assert_eq!(named.name(), "personal");
        assert_eq!(format!("{named:?}"), "Route(<redacted>)");
        assert_eq!(route(None).unwrap().name(), "desktop");
        for name in ["", "Personal", "../route", "a b"] {
            assert_eq!(route(Some(name)), Err(Error::Name));
        }
    }
}
