//! Complete part headers, labels and location under the original owners.
use crate::{
    headers::Field,
    label_fields::json as labels,
    location_fields::{self, json as location},
    nfc::{self, HeaderBudget, Scratch},
    time::Tick,
    work::Meter,
};
/// Independent caller-reserved header, label and location JSON windows.
pub struct Backing<'w> {
    pub headers: super::Backing<'w>,
    pub labels: labels::Backing<'w>,
    pub content_location: &'w mut [u8],
}
/// Passive complete metadata; source/blob/response authority remains external.
pub struct View<'w> {
    pub headers: super::View<'w>,
    pub labels: labels::Retained<'w>,
    pub location: location::Retained<'w>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Headers(super::Error),
    Labels(labels::Error),
    Location(location::Error),
    Admission(nfc::Error),
    InvalidState,
}
impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Headers(error) => write!(f, "part metadata headers: {error}"),
            Self::Labels(error) => write!(f, "part metadata labels: {error}"),
            Self::Location(error) => write!(f, "part location JSON: {error}"),
            Self::Admission(error) => write!(f, "part metadata admission: {error}"),
            Self::InvalidState => f.write_str("invalid part metadata JSON state"),
        }
    }
}
impl core::error::Error for Error {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Headers(error) => Some(error),
            Self::Labels(error) => Some(error),
            Self::Location(error) => Some(error),
            Self::Admission(error) => Some(error),
            Self::InvalidState => None,
        }
    }
}
pub use super::Status;
// Header, label and location cursors never coexist as live owners.
#[allow(clippy::large_enum_variant)]
enum Owner<'a, 'w> {
    Headers(super::Cursor<'a, 'w>, labels::Backing<'w>, &'w mut [u8]),
    Labels(labels::Cursor<'a, 'w>, &'w mut Scratch, &'w mut [u8]),
    Location(location::Cursor<'a, 'w>, &'w mut Scratch),
    Budgets(&'w mut Meter, &'w mut HeaderBudget, &'w mut Scratch),
    Retired,
}
/// Bind one complete authorized entity and separate caller-reserved windows.
/// Selected field extents are mapped only into that same immutable entity.
/// All headers and JSON remain provisional through whole healthy completion.
/// ```compile_fail,E0277
/// fn copied<T: Copy>() {} copied::<td_mime::part_headers::label_json::Cursor<'_, '_>>();
/// ```
/// ```compile_fail,E0277
/// fn cloned<T: Clone>() {} cloned::<td_mime::part_headers::label_json::Cursor<'_, '_>>();
/// ```
pub struct Cursor<'a, 'w> {
    entity: super::Entity<'a>,
    owner: Owner<'a, 'w>,
    headers: Option<super::View<'w>>,
    labels: Option<labels::Retained<'w>>,
    location: Option<location::Retained<'w>>,
    failure: Option<Error>,
}
impl<'a, 'w> Cursor<'a, 'w> {
    pub fn new(
        entity: super::Entity<'a>,
        backing: Backing<'w>,
        work: &'w mut Meter,
        budget: &'w mut HeaderBudget,
        scratch: &'w mut Scratch,
    ) -> Result<Self, Error> {
        let headers = super::Cursor::new(entity, backing.headers, work, budget, scratch)
            .map_err(Error::Headers)?;
        Ok(Self {
            entity,
            owner: Owner::Headers(headers, backing.labels, backing.content_location),
            headers: None,
            labels: None,
            location: None,
            failure: None,
        })
    }
    pub fn is_complete(&self) -> bool {
        self.failure.is_none()
            && self.headers.is_some()
            && self.labels.is_some()
            && self.location.is_some()
            && matches!(self.owner, Owner::Budgets(..))
    }
    fn outcome<T>(&mut self, result: Result<T, Error>) -> Result<T, Error> {
        if let Err(error) = result {
            self.failure = Some(error);
            self.headers = None;
            self.labels = None;
            self.location = None;
            self.owner = Owner::Retired;
        }
        result
    }
    pub fn check_deadline(&mut self, now: Tick) -> Result<(), Error> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let result = match &mut self.owner {
            Owner::Headers(cursor, _, _) => cursor.check_deadline(now).map_err(Error::Headers),
            Owner::Labels(cursor, _, _) => cursor.check_deadline(now).map_err(Error::Labels),
            Owner::Location(cursor, _) => cursor.check_deadline(now).map_err(Error::Location),
            Owner::Budgets(work, budget, _) => budget
                .charge_local(work, now, 0, 0, &mut 0)
                .map_err(Error::Admission),
            Owner::Retired => Err(Error::InvalidState),
        };
        self.outcome(result)
    }
    fn field(&self, headers: &super::View<'_>, field: Field) -> Result<&'a [u8], Error> {
        let end = self
            .entity
            .base
            .checked_add(headers.header_bytes)
            .ok_or(Error::InvalidState)?;
        if field.name_start < self.entity.base
            || field.name_start > field.name_end
            || field.name_end > field.value_start
            || field.value_start > field.value_end
            || field.value_end > end
            || end > headers.body_start
        {
            return Err(Error::InvalidState);
        }
        td_header::resident::slice(
            self.entity.source,
            self.entity.base,
            field.value_start..field.value_end,
        )
        .ok_or(Error::InvalidState)
    }
    pub fn value(&self) -> Option<View<'_>> {
        if !self.is_complete() {
            return None;
        }
        let labels = self.labels.as_ref()?;
        let location = self.location.as_ref()?;
        Some(View {
            headers: self.headers?,
            labels: labels::Retained {
                content_id: labels.content_id,
                content_id_end: labels.content_id_end,
                content_language: labels.content_language,
            },
            location: location::Retained {
                selection: location.selection,
                value: location.value,
            },
        })
    }
    pub fn poll(&mut self, now: Tick) -> Result<Status, Error> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if self.is_complete() {
            return Ok(Status::Complete);
        }
        self.check_deadline(now)?;
        let result = self.step(now);
        self.outcome(result)
    }
    fn step(&mut self, now: Tick) -> Result<Status, Error> {
        match &mut self.owner {
            Owner::Headers(cursor, _, _) => {
                if cursor.poll(now).map_err(Error::Headers)? != Status::Complete {
                    return Ok(Status::Yield);
                }
                let Owner::Headers(cursor, backing, location_backing) =
                    core::mem::replace(&mut self.owner, Owner::Retired)
                else {
                    return Err(Error::InvalidState);
                };
                let (headers, work, budget, scratch) =
                    cursor.finish(now).map_err(Error::Headers)?;
                let content_id = headers
                    .content_id_field
                    .map(|field| self.field(&headers, field))
                    .transpose()?;
                let content_language = headers
                    .content_language_field
                    .map(|field| self.field(&headers, field))
                    .transpose()?;
                self.headers = Some(headers);
                self.owner = Owner::Labels(
                    labels::Cursor::new(
                        labels::Values {
                            content_id,
                            content_language,
                        },
                        backing,
                        work,
                        budget,
                    ),
                    scratch,
                    location_backing,
                );
                Ok(Status::Yield)
            }
            Owner::Labels(cursor, _, _) => {
                if cursor.poll(now).map_err(Error::Labels)? != labels::Status::Complete {
                    return Ok(Status::Yield);
                }
                let Owner::Labels(cursor, scratch, backing) =
                    core::mem::replace(&mut self.owner, Owner::Retired)
                else {
                    return Err(Error::InvalidState);
                };
                let (labels, work, budget) = cursor.finish(now).map_err(Error::Labels)?;
                self.labels = Some(labels);
                self.owner = Owner::Location(
                    location::Cursor::new(
                        location_fields::Input {
                            source: self.entity.source,
                            base: self.entity.base,
                            header_limit: self.entity.header_limit,
                            source_end: self.entity.source_end,
                        },
                        backing,
                        work,
                        budget,
                    )
                    .map_err(Error::Location)?,
                    scratch,
                );
                Ok(Status::Yield)
            }
            Owner::Location(cursor, _) => {
                if cursor.poll(now).map_err(Error::Location)? != location::Status::Complete {
                    return Ok(Status::Yield);
                }
                let Owner::Location(cursor, scratch) =
                    core::mem::replace(&mut self.owner, Owner::Retired)
                else {
                    return Err(Error::InvalidState);
                };
                let (location, work, budget) = cursor.finish(now).map_err(Error::Location)?;
                let headers = self.headers.ok_or(Error::InvalidState)?;
                if location.selection.end.body_start != headers.body_start
                    || location.selection.end.header_bytes != headers.header_bytes
                {
                    return Err(Error::InvalidState);
                }
                self.location = Some(location);
                self.owner = Owner::Budgets(work, budget, scratch);
                Ok(Status::Complete)
            }
            Owner::Budgets(..) | Owner::Retired => Err(Error::InvalidState),
        }
    }
    pub fn finish(
        mut self,
        now: Tick,
    ) -> Result<
        (
            View<'w>,
            &'w mut Meter,
            &'w mut HeaderBudget,
            &'w mut Scratch,
        ),
        Error,
    > {
        self.check_deadline(now)?;
        if !self.is_complete() {
            return Err(Error::InvalidState);
        }
        let Owner::Budgets(work, budget, scratch) = self.owner else {
            return Err(Error::InvalidState);
        };
        Ok((
            View {
                headers: self.headers.ok_or(Error::InvalidState)?,
                labels: self.labels.ok_or(Error::InvalidState)?,
                location: self.location.ok_or(Error::InvalidState)?,
            },
            work,
            budget,
            scratch,
        ))
    }
}
const _: () = assert!(
    core::mem::size_of::<Cursor<'_, '_>>() + core::mem::size_of::<HeaderBudget>() <= 6 * 1024
);

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::{
        header_select::SourceEnd,
        metadata::Context,
        time::Deadline,
        work::{Charge, Stop},
    };
    const SOURCE: &[u8] = concat!(
        "Content-Type: TeXT/HTmL;charset=UtF-8\r\n",
        "Content-Disposition: INLINE;filename*=utf-8''e%CC%81\r\n",
        "Content-ID: bad\r\nContent-ID: (x)<A@B>\r\nContent-ID: <later@id>\r\n",
        "Content-Language: bad_\r\nContent-Language: EN-us, EN-us\r\nContent-Language: fr\r\n",
        "Content-Location: a%\r\nContent-Location: ../img%2Fx\r\nContent-Location: ../later\r\n",
        "\r\nContent-ID: <body@id>\r\nContent-Location: ../body\r\n"
    )
    .as_bytes();
    struct Storage {
        heads: [u8; 128],
        charset: [u8; 32],
        name: [u8; 128],
        id: [u8; 256],
        lang: [u8; 256],
        location: [u8; 256],
    }
    impl Storage {
        fn new() -> Self {
            Self {
                heads: [0xa5; 128],
                charset: [0xa5; 32],
                name: [0xa5; 128],
                id: [0xa5; 256],
                lang: [0xa5; 256],
                location: [0xa5; 256],
            }
        }
        fn backing(&mut self, id: usize, lang: usize) -> Backing<'_> {
            Backing {
                headers: super::super::Backing {
                    heads: &mut self.heads,
                    charset: &mut self.charset,
                    filename: &mut self.name,
                },
                labels: labels::Backing {
                    content_id: &mut self.id[..id],
                    content_language: &mut self.lang[..lang],
                },
                content_location: &mut self.location,
            }
        }
    }
    fn meter() -> Meter {
        Meter::new(
            Deadline::after(Tick(0), 100).unwrap(),
            Charge {
                io_bytes: 100_000_000,
                records: 100_000_000,
                output_bytes: 100_000_000,
                ..Charge::default()
            },
        )
    }
    fn entity(source: &[u8], base: u64) -> super::super::Entity<'_> {
        super::super::Entity {
            source,
            base,
            source_end: SourceEnd::Eof,
            header_limit: 1_000_000,
            context: Context::Normal,
        }
    }
    fn drain(cursor: &mut Cursor<'_, '_>) -> Result<usize, Error> {
        for turn in 1..200_000 {
            if cursor.poll(Tick(1))? == Status::Complete {
                return Ok(turn);
            }
            assert!(cursor.value().is_none());
            assert!(!cursor.is_complete());
        }
        panic!("part label JSON did not complete")
    }
    #[test]
    fn selected_values_same_source_bounds_and_original_owner_reuse() {
        for base in [0, 37, u64::MAX - SOURCE.len() as u64] {
            let mut work = meter();
            let mut budget = HeaderBudget::new();
            let mut scratch = Scratch::new();
            let mut storage = Storage::new();
            let identity = (
                std::ptr::from_ref(&work),
                std::ptr::from_ref(&budget),
                std::ptr::from_ref(&scratch),
            );
            let mut cursor = Cursor::new(
                entity(SOURCE, base),
                storage.backing(5, 17),
                &mut work,
                &mut budget,
                &mut scratch,
            )
            .unwrap();
            drain(&mut cursor).unwrap();
            let view = cursor.value().unwrap();
            assert_eq!(view.headers.content_type, b"text/html");
            assert_eq!(view.headers.disposition, Some(b"inline".as_slice()));
            assert_eq!(view.headers.charset, Some(b"UtF-8".as_slice()));
            assert_eq!(view.headers.filename, Some("é".as_bytes()));
            assert_eq!(view.labels.content_id, Some(b"\"A@B\"".as_slice()));
            assert_eq!(view.location.value, Some(b"\"../img%2Fx\"".as_slice()));
            assert_eq!(
                view.labels.content_language,
                Some(b"[\"EN-us\",\"EN-us\"]".as_slice())
            );
            let field = view.headers.content_id_field.unwrap();
            let raw = cursor.field(&view.headers, field).unwrap();
            assert_eq!(raw, b" (x)<A@B>");
            assert_eq!(
                raw.as_ptr(),
                SOURCE[field.value_start.checked_sub(base).unwrap() as usize..].as_ptr()
            );
            for bad in [
                Field {
                    value_end: base + view.headers.header_bytes + 1,
                    ..field
                },
                Field {
                    value_start: field.value_end + 1,
                    ..field
                },
                Field {
                    name_end: field.value_start + 1,
                    ..field
                },
            ] {
                assert_eq!(cursor.field(&view.headers, bad), Err(Error::InvalidState));
            }
            if let Some(before_base) = base.checked_sub(1) {
                assert_eq!(
                    cursor.field(
                        &view.headers,
                        Field {
                            name_start: before_base,
                            ..field
                        }
                    ),
                    Err(Error::InvalidState)
                );
            }
            assert_eq!(
                cursor.field(
                    &view.headers,
                    Field {
                        name_start: field.name_end + 1,
                        ..field
                    }
                ),
                Err(Error::InvalidState)
            );
            let bad_end = super::super::View {
                body_start: base + view.headers.header_bytes - 1,
                ..view.headers
            };
            assert_eq!(cursor.field(&bad_end, field), Err(Error::InvalidState));
            if base != 0 {
                let overflow = super::super::View {
                    header_bytes: u64::MAX,
                    ..view.headers
                };
                assert_eq!(cursor.field(&overflow, field), Err(Error::InvalidState));
            }
            if base.checked_add(SOURCE.len() as u64 + 1).is_some() {
                let beyond = super::super::View {
                    header_bytes: SOURCE.len() as u64 + 1,
                    body_start: base + SOURCE.len() as u64 + 1,
                    ..view.headers
                };
                assert_eq!(
                    cursor.field(
                        &beyond,
                        Field {
                            value_end: beyond.body_start,
                            ..field
                        }
                    ),
                    Err(Error::InvalidState)
                );
            }
            assert_eq!(cursor.poll(Tick(100)), Ok(Status::Complete));
            let (_, work, budget, scratch) = cursor.finish(Tick(1)).unwrap();
            assert_eq!(
                (
                    std::ptr::from_ref(&*work),
                    std::ptr::from_ref(&*budget),
                    std::ptr::from_ref(&*scratch)
                ),
                identity
            );
            let mut next = Storage::new();
            let backing = next.backing(0, 0);
            let mut next = super::super::Cursor::new(
                entity(b"\r\n", 0),
                backing.headers,
                work,
                budget,
                scratch,
            )
            .unwrap();
            for _ in 0..10000 {
                if next.poll(Tick(1)).unwrap() == Status::Complete {
                    break;
                }
            }
            let (_, work, budget, scratch) = next.finish(Tick(1)).unwrap();
            assert_eq!(
                (
                    std::ptr::from_ref(&*work),
                    std::ptr::from_ref(&*budget),
                    std::ptr::from_ref(&*scratch)
                ),
                identity
            );
            assert!(storage.id[5..].iter().all(|b| *b == 0xa5));
            assert!(storage.lang[17..].iter().all(|b| *b == 0xa5));
        }
        let mut work = meter();
        let mut budget = HeaderBudget::new();
        let mut scratch = Scratch::new();
        let mut storage = Storage::new();
        let mut cursor = Cursor::new(
            entity(b"\r\nContent-ID: <body@id>\r\n", 3),
            storage.backing(0, 0),
            &mut work,
            &mut budget,
            &mut scratch,
        )
        .unwrap();
        drain(&mut cursor).unwrap();
        let (view, _, _, _) = cursor.finish(Tick(1)).unwrap();
        assert_eq!(view.headers.body_start, 5);
        assert_eq!(view.labels.content_id, None);
        assert_eq!(view.labels.content_language, None);
        assert_eq!(view.location.value, None);
        assert!(storage.id.iter().all(|b| *b == 0xa5));
        assert!(storage.lang.iter().all(|b| *b == 0xa5));
    }
    #[test]
    fn every_label_capacity_cut_hides_completed_headers_and_pair() {
        for kind in 0..2 {
            for cap in 0..if kind == 0 { 5 } else { 17 } {
                let mut work = meter();
                let mut budget = HeaderBudget::new();
                let mut scratch = Scratch::new();
                let mut storage = Storage::new();
                let mut cursor = Cursor::new(
                    entity(SOURCE, 0),
                    storage.backing(
                        if kind == 0 { cap } else { 5 },
                        if kind == 1 { cap } else { 17 },
                    ),
                    &mut work,
                    &mut budget,
                    &mut scratch,
                )
                .unwrap();
                let error = Error::Labels(labels::Error::OutputCapacity);
                assert_eq!(drain(&mut cursor), Err(error));
                assert!(cursor.value().is_none());
                assert!(!cursor.is_complete());
                assert!(cursor.headers.is_none());
                assert!(cursor.labels.is_none());
                assert!(cursor.location.is_none());
                assert!(matches!(cursor.owner, Owner::Retired));
                assert_eq!(cursor.check_deadline(Tick(100)), Err(error));
                assert_eq!(cursor.finish(Tick(1)).err(), Some(error));
                assert_eq!(work.stopped(), None);
            }
        }
    }

    #[derive(Debug, Eq, PartialEq)]
    struct Costs {
        work: Charge,
        bytes: u64,
        steps: u64,
    }
    fn costs(work: &Meter, budget: &HeaderBudget) -> Costs {
        Costs {
            work: work.remaining(),
            bytes: budget.source_bytes_remaining(),
            steps: budget.steps_remaining(),
        }
    }
    fn standalone_prefix(cut: usize) -> (Costs, bool) {
        let mut work = meter();
        let mut budget = HeaderBudget::new();
        let mut scratch = Scratch::new();
        let mut storage = Storage::new();
        let mut complete = false;
        {
            let backing = storage.backing(5, 17);
            let mut cursor = super::super::Cursor::new(
                entity(SOURCE, 37),
                backing.headers,
                &mut work,
                &mut budget,
                &mut scratch,
            )
            .unwrap();
            let mut header_turns = 0;
            for _ in 0..cut {
                header_turns += 1;
                if cursor.poll(Tick(1)).unwrap() == Status::Complete {
                    break;
                }
            }
            if let Ok((view, work, budget, _)) = cursor.finish(Tick(1)) {
                let values = labels::Values {
                    content_id: view.content_id_field.map(|field| {
                        td_header::resident::slice(SOURCE, 37, field.value_start..field.value_end)
                            .unwrap()
                    }),
                    content_language: view.content_language_field.map(|field| {
                        td_header::resident::slice(SOURCE, 37, field.value_start..field.value_end)
                            .unwrap()
                    }),
                };
                let mut cursor = labels::Cursor::new(values, backing.labels, work, budget);
                let mut label_turns = 0;
                for _ in header_turns..cut {
                    label_turns += 1;
                    if cursor.poll(Tick(1)).unwrap() == labels::Status::Complete {
                        break;
                    }
                }
                if let Ok((_, work, budget)) = cursor.finish(Tick(1)) {
                    let mut cursor = location::Cursor::new(
                        location_fields::Input {
                            source: SOURCE,
                            base: 37,
                            header_limit: 1_000_000,
                            source_end: SourceEnd::Eof,
                        },
                        backing.content_location,
                        work,
                        budget,
                    )
                    .unwrap();
                    for _ in header_turns + label_turns..cut {
                        if cursor.poll(Tick(1)).unwrap() == location::Status::Complete {
                            complete = true;
                            break;
                        }
                    }
                    assert_eq!(cursor.finish(Tick(1)).is_ok(), complete);
                }
            }
        }
        (costs(&work, &budget), complete)
    }
    #[test]
    fn every_turn_matches_standalone_header_label_and_location_costs() {
        let mut work = meter();
        let mut budget = HeaderBudget::new();
        let mut scratch = Scratch::new();
        let mut storage = Storage::new();
        let mut cursor = Cursor::new(
            entity(SOURCE, 37),
            storage.backing(5, 17),
            &mut work,
            &mut budget,
            &mut scratch,
        )
        .unwrap();
        let turns = drain(&mut cursor).unwrap();
        cursor.finish(Tick(1)).unwrap();
        for cut in 0..=turns {
            let mut work = meter();
            let mut budget = HeaderBudget::new();
            let mut scratch = Scratch::new();
            let mut storage = Storage::new();
            {
                let mut cursor = Cursor::new(
                    entity(SOURCE, 37),
                    storage.backing(5, 17),
                    &mut work,
                    &mut budget,
                    &mut scratch,
                )
                .unwrap();
                for _ in 0..cut {
                    cursor.poll(Tick(1)).unwrap();
                }
                assert_eq!(cursor.is_complete(), cut == turns);
                assert_eq!(cursor.finish(Tick(1)).is_ok(), cut == turns);
            }
            let (expected, complete) = standalone_prefix(cut);
            assert_eq!(complete, cut == turns, "completion cut {cut}");
            assert_eq!(costs(&work, &budget), expected, "cost cut {cut}");
        }
    }

    fn limited(kind: usize, cap: u64) -> (Meter, HeaderBudget) {
        let mut work = meter();
        let mut budget = HeaderBudget::new();
        if kind < 2 {
            let bytes = if kind == 0 {
                budget.source_bytes_remaining() - cap
            } else {
                0
            };
            let steps = if kind == 1 {
                budget.steps_remaining() - cap
            } else {
                0
            };
            budget
                .charge_local(&mut meter(), Tick(1), bytes, steps, &mut 0)
                .unwrap();
        } else {
            let mut grants = work.remaining();
            match kind {
                2 => grants.io_bytes = cap,
                3 => grants.records = cap,
                4 => grants.output_bytes = cap,
                _ => panic!("bad resource"),
            };
            work = Meter::new(Deadline::after(Tick(0), 100).unwrap(), grants);
        }
        (work, budget)
    }
    fn standalone_refusal(kind: usize, cap: u64) -> Option<Error> {
        let (mut work, mut budget) = limited(kind, cap);
        let mut scratch = Scratch::new();
        let mut storage = Storage::new();
        let backing = storage.backing(5, 17);
        let mut cursor = super::super::Cursor::new(
            entity(SOURCE, 0),
            backing.headers,
            &mut work,
            &mut budget,
            &mut scratch,
        )
        .unwrap();
        let mut complete = false;
        for _ in 0..200_000 {
            match cursor.poll(Tick(1)) {
                Ok(Status::Complete) => {
                    complete = true;
                    break;
                }
                Ok(Status::Yield) => {}
                Err(error) => return Some(Error::Headers(error)),
            }
        }
        assert!(complete);
        let (view, work, budget, _) = match cursor.finish(Tick(1)) {
            Ok(value) => value,
            Err(error) => return Some(Error::Headers(error)),
        };
        let values = labels::Values {
            content_id: view.content_id_field.map(|field| {
                td_header::resident::slice(SOURCE, 0, field.value_start..field.value_end).unwrap()
            }),
            content_language: view.content_language_field.map(|field| {
                td_header::resident::slice(SOURCE, 0, field.value_start..field.value_end).unwrap()
            }),
        };
        let mut cursor = labels::Cursor::new(values, backing.labels, work, budget);
        let mut complete = false;
        for _ in 0..200_000 {
            match cursor.poll(Tick(1)) {
                Ok(labels::Status::Complete) => {
                    complete = true;
                    break;
                }
                Ok(labels::Status::Yield) => {}
                Err(error) => return Some(Error::Labels(error)),
            }
        }
        assert!(complete);
        let (_, work, budget) = match cursor.finish(Tick(1)) {
            Ok(value) => value,
            Err(error) => return Some(Error::Labels(error)),
        };
        let mut cursor = location::Cursor::new(
            location_fields::Input {
                source: SOURCE,
                base: 0,
                header_limit: 1_000_000,
                source_end: SourceEnd::Eof,
            },
            backing.content_location,
            work,
            budget,
        )
        .unwrap();
        let mut complete = false;
        for _ in 0..200_000 {
            match cursor.poll(Tick(1)) {
                Ok(location::Status::Complete) => {
                    complete = true;
                    break;
                }
                Ok(location::Status::Yield) => {}
                Err(error) => return Some(Error::Location(error)),
            }
        }
        assert!(complete);
        cursor.finish(Tick(1)).err().map(Error::Location)
    }

    #[test]
    fn every_original_resource_cut_and_exact_grants() {
        let mut work = meter();
        let initial = work.remaining();
        let mut budget = HeaderBudget::new();
        let mut scratch = Scratch::new();
        let mut storage = Storage::new();
        let mut cursor = Cursor::new(
            entity(SOURCE, 0),
            storage.backing(5, 17),
            &mut work,
            &mut budget,
            &mut scratch,
        )
        .unwrap();
        drain(&mut cursor).unwrap();
        cursor.finish(Tick(1)).unwrap();
        let used = [
            HeaderBudget::new().source_bytes_remaining() - budget.source_bytes_remaining(),
            HeaderBudget::new().steps_remaining() - budget.steps_remaining(),
            initial.io_bytes - work.remaining().io_bytes,
            initial.records - work.remaining().records,
            initial.output_bytes - work.remaining().output_bytes,
        ];
        assert!(used.iter().all(|cost| *cost > 0));
        for (kind, cost) in used.into_iter().enumerate() {
            for cap in 0..cost {
                let (mut work, mut budget) = limited(kind, cap);
                let mut scratch = Scratch::new();
                let mut storage = Storage::new();
                let mut cursor = Cursor::new(
                    entity(SOURCE, 0),
                    storage.backing(5, 17),
                    &mut work,
                    &mut budget,
                    &mut scratch,
                )
                .unwrap();
                let error = drain(&mut cursor).unwrap_err();
                assert_eq!(Some(error), standalone_refusal(kind, cap));
                assert!(matches!(cursor.owner, Owner::Retired));
                assert!(cursor.value().is_none());
                assert!(!cursor.is_complete());
                assert!(cursor.headers.is_none());
                assert!(cursor.labels.is_none());
                assert!(cursor.location.is_none());
                assert_eq!(cursor.poll(Tick(100)), Err(error));
                assert_eq!(cursor.finish(Tick(1)).err(), Some(error));
                if kind < 2 {
                    assert_eq!(work.stopped(), None);
                    let mut next = crate::language::Cursor::new(b"fr", &mut work, &mut budget);
                    assert_eq!(
                        next.check_deadline(Tick(1)),
                        Err(crate::language::Error::InterpretationLimit)
                    );
                } else {
                    assert_eq!(
                        work.stopped(),
                        Some(match kind {
                            2 => Stop::IoBytes,
                            3 => Stop::Records,
                            4 => Stop::OutputBytes,
                            _ => panic!("bad resource"),
                        })
                    );
                }
            }
        }
        let mut work = Meter::new(
            Deadline::after(Tick(0), 100).unwrap(),
            Charge {
                io_bytes: used[2],
                records: used[3],
                output_bytes: used[4],
                ..Charge::default()
            },
        );
        let mut budget = HeaderBudget::new();
        let mut scratch = Scratch::new();
        let mut storage = Storage::new();
        budget
            .charge_local(
                &mut meter(),
                Tick(1),
                budget.source_bytes_remaining() - used[0],
                budget.steps_remaining() - used[1],
                &mut 0,
            )
            .unwrap();
        let mut cursor = Cursor::new(
            entity(SOURCE, 0),
            storage.backing(5, 17),
            &mut work,
            &mut budget,
            &mut scratch,
        )
        .unwrap();
        drain(&mut cursor).unwrap();
        cursor.finish(Tick(1)).unwrap();
        assert_eq!(budget.source_bytes_remaining(), 0);
        assert_eq!(budget.steps_remaining(), 0);
        assert_eq!(work.remaining(), Charge::default());
        assert_eq!(work.stopped(), None);
    }

    #[test]
    fn fresh_admission_and_premature_finish_at_every_composition_cut() {
        let mut work = meter();
        let mut budget = HeaderBudget::new();
        let mut scratch = Scratch::new();
        let mut storage = Storage::new();
        let mut cursor = Cursor::new(
            entity(SOURCE, 0),
            storage.backing(5, 17),
            &mut work,
            &mut budget,
            &mut scratch,
        )
        .unwrap();
        let turns = drain(&mut cursor).unwrap();
        cursor.finish(Tick(1)).unwrap();
        for cut in 0..=turns {
            for trial in 0..3 {
                let mut work = meter();
                let mut budget = HeaderBudget::new();
                let mut scratch = Scratch::new();
                let mut storage = Storage::new();
                let mut cursor = Cursor::new(
                    entity(SOURCE, 0),
                    storage.backing(5, 17),
                    &mut work,
                    &mut budget,
                    &mut scratch,
                )
                .unwrap();
                for _ in 0..cut {
                    cursor.poll(Tick(1)).unwrap();
                }
                let phase = match &cursor.owner {
                    Owner::Headers(..) => 0,
                    Owner::Labels(..) => 1,
                    Owner::Location(..) => 2,
                    Owner::Budgets(..) => 3,
                    Owner::Retired => panic!("healthy prefix retired"),
                };
                let assert_context = |error| {
                    assert!(matches!(
                        (phase, error),
                        (0, Error::Headers(_))
                            | (1, Error::Labels(_))
                            | (2, Error::Location(_))
                            | (3, Error::Admission(_))
                    ));
                };
                if trial == 0 {
                    let error = cursor.check_deadline(Tick(100)).unwrap_err();
                    assert_context(error);
                    assert!(cursor.value().is_none());
                    assert!(!cursor.is_complete());
                    assert!(cursor.headers.is_none());
                    assert!(cursor.labels.is_none());
                    assert!(cursor.location.is_none());
                    assert_eq!(cursor.finish(Tick(1)).err(), Some(error));
                    assert_eq!(work.stopped(), Some(Stop::Deadline));
                } else if trial == 1 {
                    let error = cursor.finish(Tick(100)).err().unwrap();
                    assert_context(error);
                    assert_eq!(work.stopped(), Some(Stop::Deadline));
                } else if cut == turns {
                    assert!(cursor.finish(Tick(1)).is_ok());
                } else {
                    assert_eq!(cursor.finish(Tick(1)).err(), Some(Error::InvalidState));
                    assert_eq!(work.stopped(), None);
                }
            }
        }
    }
    #[test]
    fn first_empty_repair_and_absence_preserve_complete_part_metadata() {
        type Case = (&'static [u8], Option<&'static [u8]>, bool, bool);
        let cases: [Case; 4] = [
            (
                concat!(
                    "Content-ID: <id@a>\r\nContent-Language: fr\r\n",
                    "Content-Location: \r\nContent-Location: ../later\r\n\r\n"
                )
                .as_bytes(),
                Some(b"\"\""),
                false,
                false,
            ),
            (
                concat!(
                    "Content-ID: <id@a>\r\nContent-Language: fr\r\n",
                    "Content-Location: =?utf-8?Q?=FF?=\r\n\r\n"
                )
                .as_bytes(),
                Some("\"�\"".as_bytes()),
                true,
                true,
            ),
            (
                concat!(
                    "Content-ID: <id@a>\r\nContent-Language: fr\r\n",
                    "Content-Location: =?ascii?Q?=01?=\r\nContent-Location: ../later\r\n\r\n"
                )
                .as_bytes(),
                Some(b"\"\""),
                true,
                false,
            ),
            (
                concat!(
                    "Content-ID: <id@a>\r\nContent-Language: fr\r\n",
                    "Content-Location: a%\r\n\r\nContent-Location: ../body"
                )
                .as_bytes(),
                None,
                false,
                false,
            ),
        ];
        for (source, wanted, encoded, repair) in cases {
            let mut work = meter();
            let mut budget = HeaderBudget::new();
            let mut scratch = Scratch::new();
            let mut storage = Storage::new();
            let mut cursor = Cursor::new(
                entity(source, 37),
                storage.backing(256, 256),
                &mut work,
                &mut budget,
                &mut scratch,
            )
            .unwrap();
            drain(&mut cursor).unwrap();
            let (view, _, _, _) = cursor.finish(Tick(1)).unwrap();
            assert_eq!(view.headers.content_type, b"text/plain");
            assert_eq!(view.labels.content_id, Some(b"\"id@a\"".as_slice()));
            assert_eq!(view.labels.content_language, Some(b"[\"fr\"]".as_slice()));
            assert_eq!(view.location.value, wanted);
            assert_eq!(
                view.location.selection.content_location.is_some(),
                wanted.is_some()
            );
            assert_eq!(
                view.location.selection.location_end.is_some(),
                wanted.is_some()
            );
            if let Some(end) = view.location.selection.location_end {
                assert_eq!(end.encoded_words, encoded);
                assert_eq!(end.encoding_problem, repair);
            }
            assert_eq!(
                view.location.selection.end.body_start,
                view.headers.body_start
            );
            assert_eq!(
                view.location.selection.end.header_bytes,
                view.headers.header_bytes
            );
        }
    }
    #[test]
    fn every_location_capacity_cut_retires_completed_headers_and_label_pair() {
        let wanted = b"\"../img%2Fx\"";
        for cap in 0..=wanted.len() {
            let mut work = meter();
            let mut budget = HeaderBudget::new();
            let mut scratch = Scratch::new();
            let mut storage = Storage::new();
            let Backing {
                headers,
                labels,
                content_location,
            } = storage.backing(5, 17);
            let backing = Backing {
                headers,
                labels,
                content_location: content_location.get_mut(..cap).unwrap(),
            };
            let mut cursor = Cursor::new(
                entity(SOURCE, 37),
                backing,
                &mut work,
                &mut budget,
                &mut scratch,
            )
            .unwrap();
            let result = drain(&mut cursor);
            if cap < wanted.len() {
                let error = Error::Location(location::Error::Retention(
                    crate::location_field::retained::Error::OutputCapacity,
                ));
                assert_eq!(result, Err(error));
                assert!(cursor.value().is_none());
                assert!(cursor.headers.is_none());
                assert!(cursor.labels.is_none());
                assert!(cursor.location.is_none());
                assert!(matches!(cursor.owner, Owner::Retired));
                assert_eq!(cursor.check_deadline(Tick(100)), Err(error));
                assert_eq!(cursor.finish(Tick(1)).err(), Some(error));
                assert_eq!(work.stopped(), None);
            } else {
                let (view, _, _, _) = cursor.finish(Tick(1)).unwrap();
                assert_eq!(view.location.value, Some(wanted.as_slice()));
            }
            assert!(storage
                .location
                .get(cap..)
                .unwrap()
                .iter()
                .all(|byte| *byte == 0xa5));
        }
    }
    #[test]
    fn defensive_location_boundary_mismatch_retires_all_groups() {
        for mismatch_body in [false, true] {
            let mut work = meter();
            let mut budget = HeaderBudget::new();
            let mut scratch = Scratch::new();
            let mut storage = Storage::new();
            let mut cursor = Cursor::new(
                entity(SOURCE, 37),
                storage.backing(256, 256),
                &mut work,
                &mut budget,
                &mut scratch,
            )
            .unwrap();
            let mut location_phase = false;
            for _ in 0..100_000 {
                if matches!(cursor.owner, Owner::Location(..)) {
                    location_phase = true;
                    break;
                }
                assert_eq!(cursor.poll(Tick(1)).unwrap(), Status::Yield);
            }
            assert!(location_phase);
            let headers = cursor.headers.as_mut().unwrap();
            if mismatch_body {
                headers.body_start += 1;
            } else {
                headers.header_bytes += 1;
            }
            assert_eq!(drain(&mut cursor), Err(Error::InvalidState));
            assert!(cursor.value().is_none());
            assert!(cursor.headers.is_none());
            assert!(cursor.labels.is_none());
            assert!(cursor.location.is_none());
            assert!(matches!(cursor.owner, Owner::Retired));
            assert_eq!(cursor.finish(Tick(1)).err(), Some(Error::InvalidState));
            assert_eq!(work.stopped(), None);
        }
    }
    #[test]
    fn location_nesting_refusal_cannot_publish_previous_metadata_or_choose_later() {
        let source = format!(
            concat!(
                "Content-ID: <id@a>\r\nContent-Language: fr\r\n",
                "Content-Location: {}x{}\r\nContent-Location: ../later\r\n\r\n"
            ),
            "(".repeat(33),
            ")".repeat(33)
        );
        let mut work = meter();
        let mut budget = HeaderBudget::new();
        let mut scratch = Scratch::new();
        let mut storage = Storage::new();
        let mut cursor = Cursor::new(
            entity(source.as_bytes(), 37),
            storage.backing(256, 256),
            &mut work,
            &mut budget,
            &mut scratch,
        )
        .unwrap();
        let error = Error::Location(location::Error::Selection(
            location_fields::Error::Location(crate::location_field::Error::Selection(
                crate::location_selection::Error::NestingLimit,
            )),
        ));
        assert_eq!(drain(&mut cursor), Err(error));
        assert!(cursor.value().is_none());
        assert!(cursor.headers.is_none());
        assert!(cursor.labels.is_none());
        assert!(cursor.location.is_none());
        assert!(matches!(cursor.owner, Owner::Retired));
        assert_eq!(cursor.finish(Tick(1)).err(), Some(error));
        assert_eq!(work.stopped(), None);
    }
    #[test]
    fn retained_header_prefix_requires_definitive_boundary_and_keeps_metadata() {
        let end = SOURCE.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let mut work = meter();
        let mut budget = HeaderBudget::new();
        let mut scratch = Scratch::new();
        let mut storage = Storage::new();
        let mut full = Cursor::new(
            entity(SOURCE, 123),
            storage.backing(256, 256),
            &mut work,
            &mut budget,
            &mut scratch,
        )
        .unwrap();
        drain(&mut full).unwrap();
        let expected = full.finish(Tick(1)).unwrap().0;
        for cut in 0..=SOURCE.len() {
            let mut work = meter();
            let mut budget = HeaderBudget::new();
            let mut scratch = Scratch::new();
            let mut storage = Storage::new();
            let mut input = entity(&SOURCE[..cut], 123);
            input.source_end = SourceEnd::Prefix;
            let mut cursor = Cursor::new(
                input,
                storage.backing(256, 256),
                &mut work,
                &mut budget,
                &mut scratch,
            )
            .unwrap();
            if cut < end {
                let error = Error::Headers(super::super::Error::Metadata(
                    crate::metadata::Error::Truncated,
                ));
                assert_eq!(drain(&mut cursor), Err(error));
                assert!(cursor.value().is_none());
                assert_eq!(cursor.poll(Tick(1)), Err(error));
                assert_eq!(cursor.finish(Tick(1)).err(), Some(error));
            } else {
                drain(&mut cursor).unwrap();
                let view = cursor.finish(Tick(1)).unwrap().0;
                assert_eq!(view.headers, expected.headers);
                assert_eq!(view.labels.content_id, expected.labels.content_id);
                assert_eq!(
                    view.labels.content_language,
                    expected.labels.content_language
                );
                assert_eq!(view.location.value, expected.location.value);
            }
        }
    }
}
