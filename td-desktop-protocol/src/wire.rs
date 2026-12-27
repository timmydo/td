pub const PROGRAM: &str = "td-desktop";
pub const NATIVE_VERSION: u32 = 2;
pub const SIZED_VERSION: u32 = 3;
pub const VOICE_VERSION: u32 = 4;
pub const PROMPT_VERSION: u32 = 5;
pub const CAPTION_VERSION: u32 = 6;
pub const RETURN_VERSION: u32 = 7;
pub const HISTORY_VERSION: u32 = 8;
pub const VERSION: u32 = 9;
pub const MAX_PROMPT: usize = 2048;

pub fn valid_prompt(text: &[u8]) -> bool {
    (1..=MAX_PROMPT).contains(&text.len())
        && text.iter().all(|b| (32..=126).contains(b))
        && text.iter().any(u8::is_ascii_graphic)
}
pub const MAX_TEXT: usize = 64 * 1024;
pub const MAX_PIXELS: usize = 4096 * 2160;
pub const MAX_REPLY: usize = 1 + 8 + 4 + MAX_PIXELS * 4;
pub const MAX_VOICE: usize = 60 * 16000 * 2;
pub const MAX_REQUEST: usize = 1 + MAX_PROMPT + MAX_VOICE;

pub fn valid_caption(words: &[u8]) -> bool {
    if !matches!(words.len(), 512 | MAX_PROMPT) {
        return false;
    }
    let len = words.iter().position(|b| *b == 0).unwrap_or(words.len());
    let (text, pad) = words.split_at(len);
    text.iter().all(|b| (32..=126).contains(b))
        && text.iter().any(u8::is_ascii_graphic)
        && pad.iter().all(|b| *b == 0)
}

pub fn valid_voice(size: usize) -> bool {
    (3200..=MAX_VOICE).contains(&size) && size.is_multiple_of(2)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invalid;

impl core::fmt::Display for Invalid {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("invalid desktop message")
    }
}

impl core::error::Error for Invalid {}

/// Serial of the output geometry the viewer used to translate its pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Output(pub core::num::NonZeroU64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Zero-based pixels from the top left of the named output.
pub struct Position {
    pub output: Output,
    pub x: u16,
    pub y: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Voice(&'a [u8]),
    /// Displayed caption for the log, followed by the actual voice input.
    Spoken(&'a [u8], &'a [u8]),
    Prompt(&'a [u8]),
    Frame,
    /// Linux evdev keycode, as sent by wl_keyboard.key, and its transition.
    Key {
        code: u16,
        down: bool,
    },
    /// Current buttons at the absolute position. Bits 0, 1 and 2 are left,
    /// right and middle respectively.
    Pointer {
        at: Position,
        buttons: u8,
    },
    /// Wheel travel in detents. Positive x scrolls right and positive y down.
    Scroll {
        at: Position,
        x: i16,
        y: i16,
    },
    /// Set ordinary workspace dimensions in viewer buffer pixels.
    SizedFrame {
        width: u16,
        height: u16,
    },
    ReleaseAll,
    AgentAnswer {
        cancel: bool,
    },
    ReadText,
    PrepareText,
    WriteText {
        revision: u64,
        text: &'a str,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    Applied,
    /// Ordinary desktop input or output is unavailable for this request.
    Unavailable,
    /// The viewer must fetch the new geometry before its next pointer event.
    StaleOutput,
    Revision(u64),
    Text(&'a str),
    /// Tightly packed pixels, one blue, green, red and unused byte per pixel.
    Frame {
        output: Output,
        width: u16,
        height: u16,
        pixels: &'a [u8],
    },
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], Invalid> {
    let (field, rest) = bytes.split_first_chunk::<N>().ok_or(Invalid)?;
    *bytes = rest;
    Ok(*field)
}

fn output(bytes: &mut &[u8]) -> Result<Output, Invalid> {
    core::num::NonZeroU64::new(u64::from_be_bytes(take(bytes)?))
        .map(Output)
        .ok_or(Invalid)
}

impl Position {
    fn read(bytes: &mut &[u8]) -> Result<Self, Invalid> {
        Ok(Self {
            output: output(bytes)?,
            x: u16::from_be_bytes(take(bytes)?),
            y: u16::from_be_bytes(take(bytes)?),
        })
    }

    fn fields(self) -> ([u8; 8], [u8; 2], [u8; 2]) {
        (
            self.output.0.get().to_be_bytes(),
            self.x.to_be_bytes(),
            self.y.to_be_bytes(),
        )
    }
}

fn text(bytes: &[u8]) -> Result<&str, Invalid> {
    if bytes.len() > MAX_TEXT {
        return Err(Invalid);
    }
    core::str::from_utf8(bytes).map_err(|_| Invalid)
}

fn end(bytes: &[u8]) -> Result<(), Invalid> {
    if bytes.is_empty() {
        Ok(())
    } else {
        Err(Invalid)
    }
}

impl<'a> Request<'a> {
    pub fn decode(mut bytes: &'a [u8]) -> Result<Self, Invalid> {
        let request = match take(&mut bytes)? {
            [1] => Self::Frame,
            [10] => {
                let [mode] = take(&mut bytes)?;
                if mode != 1 || !valid_voice(bytes.len()) {
                    return Err(Invalid);
                }
                return Ok(Self::Voice(bytes));
            }
            [op @ (12 | 14)] => {
                let width = if op == 12 { 512 } else { MAX_PROMPT };
                let (words, pcm) = bytes.split_at_checked(width).ok_or(Invalid)?;
                if valid_caption(words) && valid_voice(pcm.len()) {
                    return Ok(Self::Spoken(words, pcm));
                }
                return Err(Invalid);
            }
            [11] if valid_prompt(bytes) => {
                return Ok(Self::Prompt(bytes));
            }
            [2] => {
                let code = u16::from_be_bytes(take(&mut bytes)?);
                let down = match take(&mut bytes)? {
                    [0] => false,
                    [1] => true,
                    _ => return Err(Invalid),
                };
                Self::Key { code, down }
            }
            [3] => {
                let at = Position::read(&mut bytes)?;
                let [buttons] = take(&mut bytes)?;
                if buttons > 7 {
                    return Err(Invalid);
                }
                Self::Pointer { at, buttons }
            }
            [4] => Self::Scroll {
                at: Position::read(&mut bytes)?,
                x: i16::from_be_bytes(take(&mut bytes)?),
                y: i16::from_be_bytes(take(&mut bytes)?),
            },
            [5] => Self::ReleaseAll,
            [13] => Self::AgentAnswer {
                cancel: match take(&mut bytes)? {
                    [0] => false,
                    [1] => true,
                    _ => return Err(Invalid),
                },
            },
            [6] => Self::ReadText,
            [7] => Self::PrepareText,
            [8] => {
                let revision = u64::from_be_bytes(take(&mut bytes)?);
                return Ok(Self::WriteText {
                    revision,
                    text: text(bytes)?,
                });
            }
            [9] => {
                let width = u16::from_be_bytes(take(&mut bytes)?);
                let height = u16::from_be_bytes(take(&mut bytes)?);
                frame_size(width, height)?;
                Self::SizedFrame { width, height }
            }
            _ => return Err(Invalid),
        };
        end(bytes)?;
        Ok(request)
    }

    /// Calls `emit` once with the validated fields in wire order. Text
    /// borrows the original message. An invalid message never calls `emit`.
    pub fn with_bytes<T>(self, emit: impl FnOnce(&[&[u8]]) -> T) -> Result<T, Invalid> {
        Ok(match self {
            Self::SizedFrame { width, height } => {
                frame_size(width, height)?;
                emit(&[&[9], &width.to_be_bytes(), &height.to_be_bytes()])
            }
            Self::Frame => emit(&[&[1]]),
            Self::Voice(pcm) if valid_voice(pcm.len()) => emit(&[&[10, 1], pcm]),
            Self::Spoken(words, pcm) if valid_caption(words) && valid_voice(pcm.len()) => {
                emit(&[&[if words.len() == 512 { 12 } else { 14 }], words, pcm])
            }
            Self::Prompt(text) if valid_prompt(text) => emit(&[&[11], text]),
            Self::Key { code, down } => {
                let [hi, lo] = code.to_be_bytes();
                emit(&[&[2, hi, lo, u8::from(down)]])
            }
            Self::Pointer { at, buttons } if buttons <= 7 => {
                let (serial, x, y) = at.fields();
                emit(&[&[3], &serial, &x, &y, &[buttons]])
            }
            Self::Scroll { at, x, y } => {
                let (serial, px, py) = at.fields();
                emit(&[&[4], &serial, &px, &py, &x.to_be_bytes(), &y.to_be_bytes()])
            }
            Self::ReleaseAll => emit(&[&[5]]),
            Self::AgentAnswer { cancel } => emit(&[&[13, u8::from(cancel)]]),
            Self::ReadText => emit(&[&[6]]),
            Self::PrepareText => emit(&[&[7]]),
            Self::WriteText { revision, text } if text.len() <= MAX_TEXT => {
                emit(&[&[8], &revision.to_be_bytes(), text.as_bytes()])
            }
            _ => return Err(Invalid),
        })
    }
}

fn frame_size(width: u16, height: u16) -> Result<usize, Invalid> {
    let count = usize::from(width)
        .checked_mul(usize::from(height))
        .ok_or(Invalid)?;
    if count == 0 || count > MAX_PIXELS {
        return Err(Invalid);
    }
    count.checked_mul(4).ok_or(Invalid)
}

impl<'a> Reply<'a> {
    pub fn decode(mut bytes: &'a [u8]) -> Result<Self, Invalid> {
        let reply = match take(&mut bytes)? {
            [1] => Self::Applied,
            [2] => Self::Unavailable,
            [3] => Self::StaleOutput,
            [4] => return Ok(Self::Text(text(bytes)?)),
            [6] => Self::Revision(u64::from_be_bytes(take(&mut bytes)?)),
            [5] => {
                let output = output(&mut bytes)?;
                let width = u16::from_be_bytes(take(&mut bytes)?);
                let height = u16::from_be_bytes(take(&mut bytes)?);
                if bytes.len() != frame_size(width, height)? {
                    return Err(Invalid);
                }
                return Ok(Self::Frame {
                    output,
                    width,
                    height,
                    pixels: bytes,
                });
            }
            _ => return Err(Invalid),
        };
        end(bytes)?;
        Ok(reply)
    }

    /// Calls `emit` once with the validated fields in wire order. Text and pixels
    /// borrow the original message. An invalid message never calls `emit`.
    pub fn with_bytes<T>(self, emit: impl FnOnce(&[&[u8]]) -> T) -> Result<T, Invalid> {
        Ok(match self {
            Self::Revision(id) => emit(&[&[6], &id.to_be_bytes()]),
            Self::Applied => emit(&[&[1]]),
            Self::Unavailable => emit(&[&[2]]),
            Self::StaleOutput => emit(&[&[3]]),
            Self::Text(s) if s.len() <= MAX_TEXT => emit(&[&[4], s.as_bytes()]),
            Self::Frame {
                output,
                width,
                height,
                pixels,
            } if frame_size(width, height)? == pixels.len() => emit(&[
                &[5],
                &output.0.get().to_be_bytes(),
                &width.to_be_bytes(),
                &height.to_be_bytes(),
                pixels,
            ]),
            _ => return Err(Invalid),
        })
    }
}
