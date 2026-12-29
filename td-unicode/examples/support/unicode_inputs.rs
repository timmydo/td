//! Cold tooling inputs; neither this module nor the corpora enter the service.
#![forbid(unsafe_code)]
use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};
#[path = "../../../engine/src/sha256.rs"]
#[allow(dead_code)]
pub(crate) mod sha256;

#[derive(Clone, Copy, Debug)]
pub struct Pin {
    pub name: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}
pub const PINS: &[Pin] = &[
    Pin {
        name: "LineBreak.txt",
        bytes: 263180,
        sha256: "e6a18fa91f8f6a6f8e534b1d3f128c21ada45bfe152eb6b1bcc5e15fd8ac92e6",
    },
    Pin {
        name: "UnicodeData.txt",
        bytes: 2198209,
        sha256: "2e1efc1dcb59c575eedf5ccae60f95229f706ee6d031835247d843c11d96470c",
    },
    Pin {
        name: "DerivedNormalizationProps.txt",
        bytes: 1377582,
        sha256: "71fd6a206a2c0cdd41feb6b7f656aa31091db45e9cedc926985d718397f9e488",
    },
    Pin {
        name: "NormalizationTest.txt",
        bytes: 2827429,
        sha256: "5019ffd530751a741900c849c0e010332f142a3612234639bd200b82138a87db",
    },
    Pin {
        name: "CaseFolding.txt",
        bytes: 87539,
        sha256: "ff8d8fefbf123574205085d6714c36149eb946d717a0c585c27f0f4ef58c4183",
    },
    Pin {
        name: "DerivedCoreProperties.txt",
        bytes: 1134783,
        sha256: "24c7fed1195c482faaefd5c1e7eb821c5ee1fb6de07ecdbaa64b56a99da22c08",
    },
    Pin {
        name: "PropList.txt",
        bytes: 145465,
        sha256: "130dcddcaadaf071008bdfce1e7743e04fdfbc910886f017d9f9ac931d8c64dd",
    },
    Pin {
        name: "SpecialCasing.txt",
        bytes: 17049,
        sha256: "efc25faf19de21b92c1194c111c932e03d2a5eaf18194e33f1156e96de4c9588",
    },
    Pin {
        name: "Scripts.txt",
        bytes: 192460,
        sha256: "9f5e50d3abaee7d6ce09480f325c706f485ae3240912527e651954d2d6b035bf",
    },
    Pin {
        name: "ScriptExtensions.txt",
        bytes: 20707,
        sha256: "ec2107e58825a1586acee8e0911ce18260394ac8b87e535ca325f1ccbeb06bc6",
    },
    Pin {
        name: "PropertyValueAliases.txt",
        bytes: 81858,
        sha256: "64e9a5f76f7a1e8b5a47d6a1f9a26522a251208f5276bdfa1559dac7cf2e827a",
    },
    Pin {
        name: "PropertyAliases.txt",
        bytes: 9619,
        sha256: "4441f573caf952ffece1d7c892e7715bd7136dfc26f96eb6f268bf1e474715fb",
    },
    Pin {
        name: "DerivedGeneralCategory.txt",
        bytes: 277514,
        sha256: "d62e5bab70ca74f099343f71224fa051cb1fdd61a1ab45c0488c44cfc0b6102e",
    },
    Pin {
        name: "DerivedBinaryProperties.txt",
        bytes: 17476,
        sha256: "13dd09d35a9377e33eb388a01e6581d4bfec6b2685316078c341982fa444071a",
    },
    Pin {
        name: "emoji-data.txt",
        bytes: 107324,
        sha256: "2cb2bb9455cda83e8481541ecf5b6dfda66a3bb89efa3fa7c5297eccf607b72b",
    },
    Pin {
        name: "emoji-sequences.txt",
        bytes: 194868,
        sha256: "12cc8267dc33cbd11ed32bcf6fc5dc2ad9c7a77bae1bdfba2f41b1b9b3ead8dd",
    },
    Pin {
        name: "emoji-zwj-sequences.txt",
        bytes: 277215,
        sha256: "5b25441daed2322b068c5e70cda522946a4f0274df864445a1965a92e5fc5cad",
    },
    Pin {
        name: "license.txt",
        bytes: 1995,
        sha256: "e7a93b009565cfce55919a381437ac4db883e9da2126fa28b91d12732bc53d96",
    },
];

pub struct Input {
    pub pin: Pin,
    pub text: String,
}

pub fn read(directory: &Path, pin: Pin) -> io::Result<Input> {
    let path = directory.join(pin.name);
    let metadata = std::fs::symlink_metadata(&path).map_err(|e| context(pin, "metadata", e))?;
    if !metadata.is_file() || metadata.len() != pin.bytes {
        return Err(invalid(pin, "expected regular file with pinned length"));
    }
    let file = File::open(&path).map_err(|e| context(pin, "open", e))?;
    read_opened(file, pin)
}

pub fn read_opened(file: File, pin: Pin) -> io::Result<Input> {
    let metadata = file
        .metadata()
        .map_err(|e| context(pin, "opened metadata", e))?;
    if !metadata.is_file() || metadata.len() != pin.bytes {
        return Err(invalid(pin, "opened file differs from pinned length/type"));
    }
    read_content(file, pin)
}

pub fn read_content(reader: impl Read, pin: Pin) -> io::Result<Input> {
    let limit = pin
        .bytes
        .checked_add(1)
        .ok_or_else(|| invalid(pin, "size overflow"))?;
    let capacity = usize::try_from(limit).map_err(|_| invalid(pin, "size exceeds host range"))?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(capacity).map_err(|e| {
        context(
            pin,
            "reserve",
            io::Error::new(io::ErrorKind::OutOfMemory, e),
        )
    })?;
    reader
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|e| context(pin, "read", e))?;
    if bytes.len() as u64 != pin.bytes {
        return Err(invalid(pin, "source length changed"));
    }
    let mut digest = sha256::Sha256::new();
    digest.update(&bytes);
    let value = digest.finalize();
    let mut actual = String::new();
    use std::fmt::Write;
    for byte in value {
        write!(&mut actual, "{byte:02x}")
            .map_err(|e| context(pin, "digest formatting", io::Error::other(e)))?;
    }
    if actual != pin.sha256 {
        return Err(invalid(pin, "SHA-256 differs from approved pin"));
    }
    let text = String::from_utf8(bytes)
        .map_err(|e| context(pin, "UTF-8", io::Error::new(io::ErrorKind::InvalidData, e)))?;
    Ok(Input { pin, text })
}

pub fn load(directory: &Path) -> io::Result<Vec<Input>> {
    let mut inputs = Vec::new();
    inputs
        .try_reserve_exact(PINS.len())
        .map_err(|e| io::Error::new(io::ErrorKind::OutOfMemory, e))?;
    for &pin in PINS {
        inputs.push(read(directory, pin)?);
    }
    Ok(inputs)
}
fn invalid(pin: Pin, reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: {reason}", pin.name),
    )
}

fn context(pin: Pin, stage: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {stage}: {error}", pin.name))
}
