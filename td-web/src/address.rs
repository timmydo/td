//! A parsed address and the reservation that must travel with it.
use td_alloc::{Budget, Charge};
pub use td_js_web::address::MAX_URL;
use td_url::{AddressError, Reference, Url};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TooLong {
    pub length: td_js_web::address::Length,
    pub limit: usize,
    pub partial: bool,
}

impl From<td_js_web::address::Length> for TooLong {
    fn from(length: td_js_web::address::Length) -> Self {
        Self {
            length,
            limit: MAX_URL,
            partial: false,
        }
    }
}

pub(crate) struct Held<T> {
    value: T,
    room: Option<Charge>,
}

impl<T> Held<T> {
    fn new(memory: &Budget, value: T, bytes: usize) -> Result<Self, AddressError> {
        // Ordinary addresses fit in the existing fixed allowances.
        let room = (bytes > td_url::MAX_URL)
            .then(|| memory.charge(bytes))
            .transpose()
            .map_err(|_| AddressError::Storage)?;
        Ok(Self { value, room })
    }

    /// Move both parts to a destination with its own retention slot.
    pub fn into_charged(self) -> (T, Option<Charge>) {
        (self.value, self.room)
    }
}

impl Held<Url> {
    pub fn url(
        memory: &Budget,
        value: Url,
        fragment: Option<&String>,
    ) -> Result<Self, AddressError> {
        let bytes = value.retained_bytes() + fragment.map_or(0, String::capacity);
        Self::new(memory, value, bytes)
    }

    /// A redirect can upgrade its scheme or inherit a fragment.
    pub fn redirect(
        memory: &Budget,
        value: Url,
        fragment: Option<&String>,
        room: Option<Charge>,
    ) -> Result<Self, AddressError> {
        let bytes = value.retained_bytes() + fragment.map_or(0, String::capacity);
        if room.as_ref().is_some_and(|held| held.bytes() >= bytes) {
            return Ok(Self { value, room });
        }
        Self::new(memory, value, bytes)
    }

    pub fn delivered(
        self,
        memory: &Budget,
        fragment: Option<&String>,
    ) -> Result<(Url, Option<Charge>), AddressError> {
        Self::redirect(memory, self.value, fragment, self.room).map(Self::into_charged)
    }
}

impl<T> core::ops::Deref for Held<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: core::fmt::Debug> core::fmt::Debug for Held<T> {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.value.fmt(out)
    }
}

impl<T: PartialEq> PartialEq for Held<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<T: Eq> Eq for Held<T> {}

pub(crate) fn copy(memory: &Budget, url: &Url) -> Option<Held<Url>> {
    // copy_url requests exact capacity for each component.
    let bytes = url.origin().len() + url.path_and_query().len() + url.destination.host.len();
    let room = (bytes > td_url::MAX_URL)
        .then(|| memory.charge(bytes))
        .transpose()
        .ok()?;
    Some(Held {
        value: crate::app::copy_url(memory, url)?,
        room,
    })
}

pub(crate) fn parse(memory: &Budget, text: &str) -> Result<Held<Url>, AddressError> {
    Held::url(memory, td_js_web::address::parse(memory, text)?, None)
}

/// GET replaces the action's query but keeps its fragment.
pub(crate) fn get(
    memory: &Budget,
    text: &str,
    action: Option<Held<Reference>>,
) -> Result<Held<Reference>, AddressError> {
    let url = td_js_web::address::parse(memory, text)?;
    let fragment = match action {
        Some(Held {
            value: Reference::Fetch { fragment, .. },
            ..
        }) => fragment,
        _ => None,
    };
    reference(memory, Reference::Fetch { url, fragment })
}

pub(crate) fn resolve(
    memory: &Budget,
    base: &Url,
    href: &str,
) -> Result<Held<Reference>, AddressError> {
    reference(memory, td_js_web::address::resolve(memory, base, href)?)
}

pub(crate) fn address(memory: &Budget, text: &str) -> Result<Held<Reference>, AddressError> {
    reference(memory, td_js_web::address::address(memory, text)?)
}

pub(crate) fn reference(
    memory: &Budget,
    value: Reference,
) -> Result<Held<Reference>, AddressError> {
    let bytes = match &value {
        Reference::Fetch { url, fragment } => {
            url.retained_bytes() + fragment.as_ref().map_or(0, String::capacity)
        }
        Reference::Other { scheme } => scheme.capacity(),
    };
    Held::new(memory, value, bytes)
}
