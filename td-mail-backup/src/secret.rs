//! The secret as text a person keeps, and the terminal it is shown on and
//! asked for at. Every buffer that holds it is cleared.

use crate::sealed::{Id, Secret, Wiped, SEED};
use crate::{Error, Result};
use std::fs::File;
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::AsFd;
use td_primitives::ct;
use td_primitives::sha::{Digest, Sha256};
use td_pty::RelayTerminal;

/// Crockford's base 32: no I, L, O or U.
const SYMBOLS: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CHECK: usize = 3;
/// 35 bytes are 56 symbols without a remainder.
const COUNT: usize = (SEED + CHECK) * 8 / 5;
const GROUP: usize = 4;
pub const SHOWN: usize = COUNT + COUNT / GROUP - 1;
/// What a typed character that is no symbol is held as.
const FOREIGN: u8 = 0xff;
/// A secret takes 69 bytes. This leaves room for any spacing, and ends a wrong
/// or endless input at once.
const INPUT_MOST: usize = 1024;
const DOMAIN: &[u8] = b"td-mail-backup text 1";

fn check(seed: &[u8; SEED]) -> [u8; CHECK] {
    let mut hash = Sha256::new();
    hash.update(DOMAIN);
    hash.update(seed);
    let mut check = [0; CHECK];
    for (out, byte) in check.iter_mut().zip(hash.finalize()) {
        *out = byte;
    }
    check
}

pub fn show(secret: &Secret) -> Wiped<SHOWN> {
    let mut text = Wiped([b' '; SHOWN]);
    let mut places = text
        .0
        .iter_mut()
        .enumerate()
        .filter(|(at, _)| at % (GROUP + 1) != GROUP)
        .map(|(_, place)| place);
    let (mut bits, mut held) = (0u32, 0);
    for byte in secret.0 .0.iter().copied().chain(check(&secret.0 .0)) {
        bits = bits << 8 | u32::from(byte);
        held += 8;
        while held >= 5 {
            held -= 5;
            let symbol = SYMBOLS.get((bits >> held) as usize & 31);
            if let (Some(place), Some(symbol)) = (places.next(), symbol) {
                *place = *symbol;
            }
        }
    }
    text
}

/// The text as it comes in. Spaces, dashes and line ends mean nothing, and
/// neither does the case of a letter.
pub struct Typed {
    values: Wiped<COUNT>,
    count: usize,
    /// The last one is no symbol, and more bytes of it may follow.
    partial: bool,
}

impl Typed {
    pub fn new() -> Self {
        Self {
            values: Wiped([0; COUNT]),
            count: 0,
            partial: false,
        }
    }

    pub fn enter(&mut self, byte: u8) {
        if byte.is_ascii_whitespace() || byte == b'-' {
            return;
        }
        let symbol = match byte.to_ascii_uppercase() {
            b'O' => b'0',
            b'I' | b'L' => b'1',
            other => other,
        };
        let value = SYMBOLS
            .iter()
            .position(|known| *known == symbol)
            .map_or(FOREIGN, |value| value as u8);
        // The rest of a UTF-8 character, which Backspace takes as one.
        if self.partial && byte & 0xc0 == 0x80 {
            return;
        }
        self.partial = value == FOREIGN;
        if let Some(slot) = self.values.0.get_mut(self.count) {
            *slot = value;
        }
        self.count += 1;
    }

    fn foreign(&self) -> bool {
        self.values
            .0
            .iter()
            .take(self.count)
            .any(|value| *value == FOREIGN)
    }

    fn back(&mut self) {
        self.count = self.count.saturating_sub(1);
        self.partial = false;
    }

    pub fn secret(&self) -> std::result::Result<Secret, &'static str> {
        if self.foreign() {
            return Err("there is a character in it that no secret has");
        }
        if self.count != COUNT {
            return Err("the secret has 56 characters, and this has more or fewer");
        }
        let mut bytes = Wiped([0; SEED + CHECK]);
        let mut places = bytes.0.iter_mut();
        let (mut bits, mut held) = (0u32, 0);
        for value in self.values.0 {
            bits = bits << 5 | u32::from(value);
            held += 5;
            if held >= 8 {
                held -= 8;
                if let Some(place) = places.next() {
                    *place = (bits >> held) as u8;
                }
            }
        }
        let mut seed = Wiped([0; SEED]);
        let (head, tail) = bytes.0.split_at(SEED);
        seed.0.copy_from_slice(head);
        if !ct::eq(tail, &check(&seed.0)) {
            return Err("at least one character of it is wrong");
        }
        Ok(Secret(seed))
    }
}

/// The secret alone on standard input.
pub fn from_input() -> Result<Secret> {
    // Without std's own buffer, which nobody clears.
    let mut input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    if input.is_terminal() {
        return Err(Error::Reason(
            "--secret-stdin would show the secret as you type: leave it out to be asked",
        ));
    }
    let mut typed = Typed::new();
    let mut bytes = Wiped([0; 64]);
    let mut all = 0;
    loop {
        let count = match input.read(&mut bytes.0) {
            Ok(0) => return typed.secret().map_err(Error::Reason),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(Error::from(error)),
        };
        for byte in bytes.0.iter().take(count) {
            typed.enter(*byte);
        }
        all += count;
        if typed.foreign() {
            return typed.secret().map_err(Error::Reason);
        }
        if typed.count > COUNT || all > INPUT_MOST {
            return Err(Error::Reason("standard input holds more than the secret"));
        }
    }
}

/// This process's terminal, without echo.
struct Terminal {
    keys: RelayTerminal,
    screen: File,
}

impl Terminal {
    fn open() -> Result<Self> {
        let screen = File::options()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .map_err(|_| Error::Reason("this needs a terminal"))?;
        Ok(Self {
            keys: RelayTerminal::enter(screen.try_clone()?)?,
            screen,
        })
    }

    /// Hand each key to `take` until it has an answer.
    fn until<T>(&mut self, mut take: impl FnMut(&mut File, u8) -> Result<Option<T>>) -> Result<T> {
        let given_up = || Error::Reason("given up");
        let mut bytes = Wiped([0; 64]);
        loop {
            // It returns after a tenth of a second without a key.
            let count = self.keys.read(&mut bytes.0)?;
            if !self.keys.hold()? {
                // What is still being pasted must not reach the shell.
                while self.keys.read(&mut bytes.0)? > 0 {
                    self.keys.hold()?;
                }
                return Err(Error::Reason(
                    "another program uses this terminal too and could show the secret: \
                     give an ssh in the same pipe -o BatchMode=yes. If a part of the \
                     secret is on the screen, clear it",
                ));
            }
            if self.keys.signal()?.is_some() {
                return Err(given_up());
            }
            for byte in bytes.0.iter().take(count) {
                if matches!(byte, 3 | 4) {
                    return Err(given_up());
                }
                if let Some(answer) = take(&mut self.screen, *byte)? {
                    return Ok(answer);
                }
            }
        }
    }

    fn ask(&mut self, wanted: Option<&Secret>) -> Result<Secret> {
        let mut typed = Typed::new();
        self.screen.write_all(
            b"Type or paste the secret, which does not appear, then Enter.\r\n\
              Ctrl-U begins again, Ctrl-C gives up.\r\n",
        )?;
        self.until(|screen, byte| {
            match byte {
                b'\r' | b'\n' if typed.count == 0 => {}
                // A secret written on two lines comes with an Enter in it.
                b'\r' | b'\n' if typed.count < COUNT && !typed.foreign() => {
                    write!(screen, "{} of {COUNT} characters. Go on.\r\n", typed.count)?;
                }
                b'\r' | b'\n' => {
                    let why = match typed.secret() {
                        Ok(given) => {
                            if wanted.is_none_or(|wanted| ct::eq(&wanted.0 .0, &given.0 .0)) {
                                return Ok(Some(given));
                            }
                            "this is the secret of another key"
                        }
                        Err(why) => why,
                    };
                    typed = Typed::new();
                    write!(screen, "No: {why}. Begin again.\r\n")?;
                }
                0x15 => {
                    typed = Typed::new();
                    screen.write_all(b"Begin again.\r\n")?;
                }
                0x08 | 0x7f => typed.back(),
                _ => typed.enter(byte),
            }
            Ok(None)
        })
    }
}

/// The screen a secret was on goes, and no line of it stays to scroll to.
struct Page<'a>(&'a File);

impl Drop for Page<'_> {
    fn drop(&mut self) {
        let _ = self.0.write_all(b"\x1b[H\x1b[2J\x1b[?1049l");
    }
}

/// Show the secret once, and take it back to prove that it was kept.
pub fn hand_over(secret: &Secret, id: Id) -> Result<()> {
    let mut terminal = Terminal::open()?;
    let screen = terminal.screen.try_clone()?;
    let page = Page(&screen);
    write!(
        &screen,
        "\x1b[?1049h\x1b[H\x1b[2JThe secret of mail backup key {id}:\r\n\r\n"
    )?;
    (&screen).write_all(&show(secret).0)?;
    (&screen).write_all(
        b"\r\n\r\n\
          It opens every copy that is made with this key. Without it nobody can,\r\n\
          and it is shown only now, once.\r\n\r\n\
          Put it in your password notebook, and write it on paper that you keep\r\n\
          somewhere else, both with the name of the key.\r\n\r\n\
          Enter when you have done both. Ctrl-C gives up, and there is no key.\r\n",
    )?;
    terminal.until(|_, byte| Ok(matches!(byte, b'\r' | b'\n').then_some(())))?;
    drop(page);
    terminal.ask(Some(secret)).map(|_| ())
}

pub fn from_terminal(id: Id) -> Result<Secret> {
    let mut terminal = Terminal::open()?;
    write!(
        terminal.screen,
        "This copy needs the secret of mail backup key {id}.\r\n"
    )?;
    terminal.ask(None)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    fn read(text: &[u8]) -> std::result::Result<[u8; SEED], &'static str> {
        let mut typed = Typed::new();
        text.iter().for_each(|byte| typed.enter(*byte));
        typed.secret().map(|secret| secret.0 .0)
    }

    #[test]
    fn the_text_is_the_seed_however_it_is_written() {
        let seed = std::array::from_fn(|at| at as u8);
        let text = show(&Secret(Wiped(seed))).0;
        assert_eq!(
            std::str::from_utf8(&text).unwrap(),
            "000G 40R4 0M30 E209 185G R38E 1W81 24GK 2GAH C5RR 34D1 P70X 3RFQ HT01"
        );
        assert_eq!(read(&text), Ok(seed));
        assert_eq!(read(&text.to_ascii_lowercase()), Ok(seed));
        let other: Vec<u8> = text
            .iter()
            .map(|byte| match byte {
                b'0' => b'o',
                b'1' => b'l',
                b' ' => b'-',
                other => *other,
            })
            .collect();
        assert_eq!(read(&other), Ok(seed));
    }

    #[test]
    fn backspace_takes_back_the_last_character_right_or_wrong() {
        let seed = std::array::from_fn(|at| at as u8);
        let text = show(&Secret(Wiped(seed))).0;
        for (at, slip) in [(0, "!"), (7, "u"), (30, "7"), (SHOWN, "é"), (SHOWN, "€")] {
            let mut typed = Typed::new();
            typed.back();
            text[..at].iter().for_each(|byte| typed.enter(*byte));
            slip.bytes().for_each(|byte| typed.enter(byte));
            assert!(typed.secret().is_err());
            typed.back();
            assert!(!typed.foreign());
            text[at..].iter().for_each(|byte| typed.enter(*byte));
            assert_eq!(typed.secret().map(|secret| secret.0 .0), Ok(seed), "{slip}");
        }
        // One takes back one.
        let mut typed = Typed::new();
        b"!!".iter().for_each(|byte| typed.enter(*byte));
        typed.back();
        assert!(typed.foreign());
    }

    #[test]
    fn every_wrong_character_and_every_exchange_is_found() {
        for seed in [[0; SEED], [0xff; SEED], std::array::from_fn(|at| at as u8)] {
            let text = show(&Secret(Wiped(seed))).0;
            for at in (0..SHOWN).filter(|at| text[*at] != b' ') {
                for symbol in SYMBOLS.iter().filter(|symbol| **symbol != text[at]) {
                    let mut wrong = text;
                    wrong[at] = *symbol;
                    assert!(read(&wrong).is_err(), "{at}");
                }
                let mut short = text.to_vec();
                short.remove(at);
                assert!(read(&short).is_err());
                if at + 1 < SHOWN && text[at] != text[at + 1] && text[at + 1] != b' ' {
                    let mut swapped = text;
                    swapped.swap(at, at + 1);
                    assert!(read(&swapped).is_err(), "{at}");
                }
            }
            assert!(read(&[&text[..], b"0"].concat()).is_err());
            assert!(read(&[&text[..], b"!"].concat()).is_err());
        }
        assert!(read(b"").is_err());
    }
}
