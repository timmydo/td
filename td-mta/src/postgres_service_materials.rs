//! Owner-derived, selected-profile grants for immutable inputs and active TLS pairs.
use crate::postgres_probe::Client;
use crate::{
    config::{certificate, gateway, inputs, profile::Roles, storage},
    ids::StoreEpoch,
    postgres_configuration::{Error as ConfigError, Profile},
    postgres_configuration_store::Version,
    postgres_materials,
    postgres_probe::{self, Request},
    postgres_runtime_access::{Error as AccessError, ServiceRole},
    postgres_selection::{self as selection, Error, Selection},
};
use std::time::Instant;

// PostgreSQL 17 deparses the reviewed definitions with search_path=pg_catalog.
// The owner installs the same SQL checked at startup, including all row filters.
struct View {
    name: &'static str,
    create: &'static str,
}

impl View {
    /// What `create` selects, which the server gives back.
    fn definition(&self) -> Option<&'static str> {
        let (_, definition) = self.create.split_once(" AS ")?;
        definition
            .split_once("\nREVOKE ")
            .map(|(definition, _)| definition)
    }
}

const VIEWS: &[View] = &[
    View {
        name: "active_certificates",
        create: "CREATE VIEW td_mta_service.active_certificates WITH (security_barrier=true) AS SELECT a.profile,
    a.active_generation,
    a.chain,
    a.key,
    a.settings_hash
   FROM td_mta.acme_profiles a
     JOIN td_mta_service.certificate_bindings b ON b.profile = a.profile
     JOIN td_mta.config_selection s ON s.singleton AND s.version_id = b.version_id
  WHERE b.login = SESSION_USER AND a.active_generation > 0;
REVOKE ALL ON td_mta_service.active_certificates FROM PUBLIC",
    },
    View {
        name: "material_chunks",
        create: "CREATE VIEW td_mta_service.material_chunks WITH (security_barrier=true) AS SELECT m.material_id,
    m.ordinal,
    m.bytes
   FROM td_mta.config_material_chunks m
     JOIN td_mta_service.material_bindings b ON b.material_id = m.material_id
     JOIN td_mta.config_selection s ON s.singleton AND s.version_id = b.version_id
  WHERE b.login = SESSION_USER;
REVOKE ALL ON td_mta_service.material_chunks FROM PUBLIC",
    },
    View {
        name: "materials",
        create: "CREATE VIEW td_mta_service.materials WITH (security_barrier=true) AS SELECT m.id,
    m.kind,
    m.length,
    m.checksum,
    m.chunk_count
   FROM td_mta.config_materials m
     JOIN td_mta_service.material_bindings b ON b.material_id = m.id
     JOIN td_mta.config_selection s ON s.singleton AND s.version_id = b.version_id
  WHERE b.login = SESSION_USER;
REVOKE ALL ON td_mta_service.materials FROM PUBLIC",
    },
];

pub(crate) fn scoped(request: &Request<'_>) -> bool {
    ServiceRole::for_login(request.user).is_some_and(|role| role != ServiceRole::Acme)
}

pub(crate) fn serves(role: ServiceRole, profile: Profile<'_>) -> bool {
    let bits = match role {
        ServiceRole::Frontend => Roles::JMAP,
        ServiceRole::Receive => Roles::RECEIVE,
        ServiceRole::Relay | ServiceRole::Migadu => Roles::RELAY,
        ServiceRole::Acme => return false,
    };
    role.name() == profile.name && profile.roles.bits() == bits
}

#[derive(Default)]
pub(crate) struct Bindings(Vec<ProfileBindings>);

struct ProfileBindings {
    role: ServiceRole,
    materials: Vec<postgres_materials::Version>,
    certificates: Vec<String>,
}

impl Bindings {
    pub(crate) fn include_profile(
        &mut self,
        admission: &td_alloc::Alloc,
        profile: Profile<'_>,
        parsed: &storage::Candidate,
    ) -> Result<(), ConfigError> {
        let Some(role) = ServiceRole::ALL
            .iter()
            .copied()
            .find(|role| serves(*role, profile))
        else {
            return Ok(());
        };
        let mut bindings = ProfileBindings {
            role,
            materials: Vec::new(),
            certificates: Vec::new(),
        };
        let mut server = [false; certificate::MAX_PROFILES];
        let mut gateway = [false; gateway::MAX_GATEWAYS];
        parsed
            .with_graph(|records, text| {
                let graph = records.view(text).map_err(|_| ConfigError::Profile)?;
                let certificates = graph.certificates().map_err(|_| ConfigError::Profile)?;
                for (i, used) in server.iter_mut().take(certificates.len()).enumerate() {
                    let certificate = certificates
                        .profile(i)
                        .map_err(|_| ConfigError::Profile)?
                        .ok_or(ConfigError::Profile)?;
                    *used = graph
                        .serves_certificate(certificate.name)
                        .map_err(|_| ConfigError::Profile)?;
                    if *used && certificate.mode == certificate::Mode::Acme {
                        td_alloc::push_in(
                            admission,
                            &mut bindings.certificates,
                            td_alloc::string_in(admission, certificate.name)
                                .map_err(|_| ConfigError::Capacity)?,
                        )
                        .map_err(|_| ConfigError::Capacity)?;
                    }
                }
                let gateways = graph.gateways().map_err(|_| ConfigError::Profile)?;
                for (i, used) in gateway.iter_mut().take(gateways.len()).enumerate() {
                    let entry = gateways
                        .gateway(i)
                        .map_err(|_| ConfigError::Profile)?
                        .ok_or(ConfigError::Profile)?;
                    *used = graph
                        .serves_gateway(entry.name)
                        .map_err(|_| ConfigError::Profile)?;
                }
                Ok(())
            })
            .map_err(|_| ConfigError::Profile)??;
        let mut cursor = inputs::Cursor::new(parsed).map_err(|_| ConfigError::Profile)?;
        while cursor
            .visit_next(parsed, |input| {
                use inputs::Target::*;
                let served = match input.target() {
                    CertificateKey(i) | CertificateChain(i) => server
                        .get(usize::from(i))
                        .copied()
                        .ok_or(ConfigError::Profile)?,
                    GatewayCa(i) => gateway
                        .get(usize::from(i))
                        .copied()
                        .ok_or(ConfigError::Profile)?,
                    _ => true,
                };
                if served && input.target().needed_by(profile.roles) {
                    let id = crate::postgres_profile_materials::version(input.path())
                        .map_err(ConfigError::Material)?;
                    if !bindings.materials.contains(&id) {
                        td_alloc::push_in(admission, &mut bindings.materials, id)
                            .map_err(|_| ConfigError::Capacity)?;
                    }
                }
                Ok(())
            })
            .map_err(|error| match error {
                inputs::Error::Callback(error) => error,
                _ => ConfigError::Profile,
            })?
            .is_some()
        {}
        td_alloc::push_in(admission, &mut self.0, bindings).map_err(|_| ConfigError::Capacity)
    }

    pub(crate) fn replace_if_installed(
        &self,
        client: &Client,
        version: Version,
    ) -> Result<(), Error> {
        if installed(client)? {
            self.publish_bindings(client, version)?;
        }
        Ok(())
    }

    fn publish_bindings(&self, client: &Client, version: Version) -> Result<(), Error> {
        if ServiceRole::ALL.iter().any(|role| {
            *role != ServiceRole::Acme && !self.0.iter().any(|binding| binding.role == *role)
        }) {
            return Err(Error::ServiceProfiles);
        }
        qualify_catalog(client, None).map_err(|err| {
            if err == AccessError::Privileges {
                Error::Integrity
            } else {
                Error::Database
            }
        })?;
        client.batch("DELETE FROM td_mta_service.material_bindings; DELETE FROM td_mta_service.certificate_bindings").map_err(|_| Error::Database)?;
        for binding in &self.0 {
            let mut slots = [&[][..]; inputs::MAX_SLOTS];
            let ids = slots
                .get_mut(..binding.materials.len())
                .ok_or(Error::Capacity)?;
            for (slot, id) in ids.iter_mut().zip(&binding.materials) {
                *slot = id.as_bytes();
            }
            let ids: &[&[u8]] = ids;
            let login = binding.role.login();
            client.execute("INSERT INTO td_mta_service.material_bindings (login,version_id,material_id) SELECT $1,$2,id FROM unnest($3::bytea[]) AS ids(id)", &[&login,&version.as_bytes().as_slice(),&ids]).map_err(|_| Error::Database)?;
            client.execute("INSERT INTO td_mta_service.certificate_bindings (login,version_id,profile) SELECT $1,$2,profile FROM unnest($3::text[]) AS profiles(profile)", &[&login,&version.as_bytes().as_slice(),&binding.certificates]).map_err(|_| Error::Database)?;
        }
        Ok(())
    }
}

fn installed(client: &Client) -> Result<bool, Error> {
    client
        .query_one(
            "SELECT pg_catalog.to_regnamespace('td_mta_service') IS NOT NULL",
            &[],
        )
        .map_err(|_| Error::Database)?
        .try_get(0)
        .map_err(|_| Error::Database)
}

/// Rebuild from a validated selected version. A concurrent selection or an owner
/// mismatch rolls back the entire installation. Re-running after an uncertain commit is safe.
pub fn bind(
    request: &Request<'_>,
    deadline: Instant,
    epoch: StoreEpoch,
) -> Result<Selection, Error> {
    let (selected, candidate) =
        selection::read(request, deadline, epoch)?.ok_or(Error::Conflict)?;
    let bindings = candidate.bindings;
    postgres_probe::with_mutation_client(request, deadline, move |client| {
            let receipt = client.inspect_schema().map_err(Error::Schema)?;
            if receipt.store_epoch != epoch { return Err(Error::Epoch); }
            client.batch("BEGIN ISOLATION LEVEL READ COMMITTED;
                SET LOCAL synchronous_commit=on; SET LOCAL idle_in_transaction_session_timeout=10000").map_err(|_| Error::Database)?;
            let row = client.query_one(
                "SELECT generation,version_id FROM td_mta.config_selection WHERE singleton FOR UPDATE", &[]
            ).map_err(|_| Error::Database)?;
            let generation: &[u8] = row.try_get(0).map_err(|_| Error::Database)?;
            let version: Option<&[u8]> = row.try_get(1).map_err(|_| Error::Database)?;
            if generation != selected.generation.to_be_bytes() || version != Some(selected.version.as_bytes()) {
                return Err(Error::Conflict);
            }
            if !installed(client)? {
                client.batch(include_str!("postgres_service_materials.sql")).map_err(|_| Error::Database)?;
                for view in VIEWS {
                    client.batch(view.create).map_err(|_| Error::Database)?;
                }
            }
            bindings.publish_bindings(client, selected.version)?;
            client.commit().map_err(|_| Error::Indeterminate)?;
            Ok(selected)
        }).map_err(Error::Connection)?
}

// Both owner writes and service admission require the same reviewed objects.
// Startup additionally verifies the effective rights of the authenticated login.
pub(crate) fn qualify_views(client: &Client, role: ServiceRole) -> Result<(), AccessError> {
    qualify_catalog(client, Some(role))
}

const NAMESPACE: &str = "SELECT n.nspowner=(SELECT nspowner FROM pg_catalog.pg_namespace WHERE nspname='td_mta')
    AND current_user=session_user
    AND CASE WHEN $1 THEN n.nspowner=current_user::regrole ELSE
        pg_catalog.has_schema_privilege(n.oid,'USAGE')=$2 AND NOT pg_catalog.has_schema_privilege(n.oid,'CREATE,USAGE WITH GRANT OPTION') END
    AND NOT EXISTS (SELECT FROM pg_catalog.aclexplode(n.nspacl) x WHERE x.grantee<>n.nspowner
        AND (x.grantee=0 OR x.privilege_type<>'USAGE' OR x.is_grantable))
    AND NOT EXISTS (SELECT FROM pg_catalog.pg_proc p WHERE p.pronamespace=n.oid)
    FROM pg_catalog.pg_namespace n WHERE n.nspname='td_mta_service'";

const OBJECTS: &str = "SELECT c.relname, c.relkind='v',
    c.relowner=n.nspowner AND c.relkind IN ('r','v') AND c.relpersistence='p'
    AND NOT c.relrowsecurity AND NOT c.relforcerowsecurity
    AND NOT EXISTS (SELECT FROM pg_catalog.pg_trigger t WHERE t.tgrelid=c.oid)
    AND NOT EXISTS (SELECT FROM pg_catalog.pg_rewrite r WHERE r.ev_class=c.oid AND r.rulename<>'_RETURN')
    AND NOT EXISTS (SELECT FROM pg_catalog.pg_attribute a WHERE a.attrelid=c.oid AND a.attacl IS NOT NULL)
    AND NOT EXISTS (SELECT FROM pg_catalog.aclexplode(c.relacl) x WHERE x.grantee<>c.relowner
        AND (c.relkind<>'v' OR x.grantee=0 OR x.privilege_type<>'SELECT' OR x.is_grantable))
    AND (c.relkind<>'v' OR c.reloptions=ARRAY['security_barrier=true']),
    $1 OR (pg_catalog.has_table_privilege(c.oid,'SELECT')=($2 AND c.relkind='v')
        AND pg_catalog.has_any_column_privilege(c.oid,'SELECT')=($2 AND c.relkind='v')
        AND NOT pg_catalog.has_table_privilege(c.oid,'SELECT WITH GRANT OPTION,INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER,MAINTAIN')
        AND NOT pg_catalog.has_any_column_privilege(c.oid,'SELECT WITH GRANT OPTION,INSERT,UPDATE,REFERENCES')),
    CASE WHEN c.relkind='v' THEN left(pg_catalog.pg_get_viewdef(c.oid,true),1024) END
    FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON c.relnamespace=n.oid
    WHERE n.nspname='td_mta_service' AND c.relkind<>'i' ORDER BY c.relname LIMIT 6";

fn qualify_catalog(client: &Client, role: Option<ServiceRole>) -> Result<(), AccessError> {
    let owner = role.is_none();
    let reads = role.is_some_and(|role| role != ServiceRole::Acme);
    let valid: bool = client
        .query_one(NAMESPACE, &[&owner, &reads])
        .map_err(|_| AccessError::Privileges)?
        .try_get(0)
        .map_err(|_| AccessError::Database)?;
    if !valid {
        return Err(AccessError::Privileges);
    }
    let rows = client
        .query(OBJECTS, &[&owner, &reads])
        .map_err(|_| AccessError::Database)?;
    if rows.len() != VIEWS.len() + 2 {
        return Err(AccessError::Privileges);
    }
    for row in &rows {
        let name: &str = row.try_get(0).map_err(|_| AccessError::Database)?;
        let view: bool = row.try_get(1).map_err(|_| AccessError::Database)?;
        let valid: Option<bool> = row.try_get(2).map_err(|_| AccessError::Database)?;
        let grants: bool = row.try_get(3).map_err(|_| AccessError::Database)?;
        if valid != Some(true) || !grants {
            return Err(AccessError::Privileges);
        }
        if view {
            let actual: &str = row.try_get(4).map_err(|_| AccessError::Database)?;
            if actual.len() >= 1024
                || !VIEWS
                    .iter()
                    .any(|view| view.name == name && view.definition() == Some(actual.trim()))
            {
                return Err(AccessError::Privileges);
            }
        } else if !matches!(name, "material_bindings" | "certificate_bindings") {
            return Err(AccessError::Privileges);
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config::preimage::tests::{lock, resolved, BASE};

    #[test]
    fn a_view_is_created_as_it_is_checked() {
        for View { name, create } in VIEWS {
            let view = View { name, create };
            let definition = view.definition().unwrap();
            assert!(definition.starts_with("SELECT ") && definition.ends_with(';'));
            assert_eq!(
                *create,
                format!(
                    "CREATE VIEW td_mta_service.{name} WITH (security_barrier=true) AS {definition}\nREVOKE ALL ON td_mta_service.{name} FROM PUBLIC"
                )
            );
        }
    }

    #[test]
    fn a_profile_is_published_only_after_all_its_materials_fit() {
        let _guard = lock();
        let chain = postgres_materials::Version::from_bytes([1; 16]);
        let key = postgres_materials::Version::from_bytes([2; 16]);
        let source = BASE
            .replace("/private-chain", &format!("/postgres-material/{chain}"))
            .replace("/private-key", &format!("/postgres-material/{key}"));
        let files = resolved(&source);
        let parsed = files.candidate();
        let profile = Profile {
            name: "frontend",
            roles: Roles::from_bits(Roles::JMAP).unwrap(),
            source: source.as_bytes(),
        };
        let mut bindings = Bindings::default();
        for attempts in 0..2 {
            assert_eq!(
                bindings.include_profile(&td_alloc::Alloc::new(attempts), profile, parsed),
                Err(ConfigError::Capacity)
            );
            assert!(bindings.0.is_empty());
        }
        bindings
            .include_profile(&td_alloc::Alloc::new(2), profile, parsed)
            .unwrap();
        let first = bindings.0.first().unwrap();
        assert_eq!(first.materials, [chain, key]);
        assert!(first.certificates.is_empty());
        assert_eq!(first.role, ServiceRole::Frontend);
        let source = BASE.replace(
            "mode = \"files\"\nchain_file = \"/private-chain\"\nkey_file = \"/private-key\"",
            "mode = \"acme\"",
        ) + "[acme]\ndirectory = \"https://ca.example.test/directory\"\ncontact = \"admin@example.test\"\nterms_accepted = true\n[listener \"challenge\"]\nkind = \"http01\"\nbind = \"0.0.0.0:80\"\n";
        let acme = resolved(&source);
        let profile = Profile {
            source: source.as_bytes(),
            ..profile
        };
        for attempts in 0..2 {
            assert_eq!(
                bindings.include_profile(
                    &td_alloc::Alloc::new(attempts),
                    profile,
                    acme.candidate()
                ),
                Err(ConfigError::Capacity)
            );
            assert_eq!(bindings.0.len(), 1);
            assert_eq!(bindings.0.first().unwrap().materials, [chain, key]);
        }
        bindings
            .include_profile(&td_alloc::Alloc::new(2), profile, acme.candidate())
            .unwrap();
        assert_eq!(bindings.0.get(1).unwrap().certificates, ["public"]);
    }
}
