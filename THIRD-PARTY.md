# Third-party material

td's own code is MIT (see [LICENSE](LICENSE)). The material below is not
td's own work, or derives from someone else's, and keeps its own terms.
[LICENSES/](LICENSES) holds the texts those terms ask to travel with the
material: upstream's own copies, except where a row says otherwise. CC0
asks for none, and CC-BY-SA is named by its URI, as its terms allow.
Upstream sources and the crates of upstream utilities fetched at build
time carry their own licenses outside this tree.

## Code in td's programs

Permissive terms, which ask that the notice travel with the code.

| Where | What | From | Terms |
|---|---|---|---|
| `td-av1/src/transform.rs`, `td-av1/src/intra.rs` (the entropy coder; the encoder's cost table, RD scale and multipliers, fit constants, trellis and end-of-block token shapes; the `libaom_directional` test oracle), `td-av1/src/cdf.rs`, `td-av1/src/deblock.rs` | AV1 transforms, entropy coder, encoder decisions, default CDFs in libaom's form, loop filter (whose kernels dav1d shares), and a directional-prediction oracle in libaom's shape; where the AV1 specification defines the arithmetic, libaom is the form it was taken in | libaom 3.9.1, Copyright (c) 2001-2016, Alliance for Open Media (its LICENSE file says 2016) | BSD-2-Clause ([LICENSES/BSD-2-Clause-libaom.txt](LICENSES/BSD-2-Clause-libaom.txt)), with the Alliance for Open Media Patent License 1.0, which asks to sit at the root of the implementation's source: [td-av1/PATENTS](td-av1/PATENTS) |
| `td-av1/src/cdef.rs` | CDEF filter kernels | dav1d 1.5.1, Copyright © 2018-2019, VideoLAN and dav1d authors; Copyright © 2018, Two Orioles, LLC | BSD-2-Clause ([LICENSES/BSD-2-Clause-dav1d.txt](LICENSES/BSD-2-Clause-dav1d.txt)) |
| `td-photo-core/src/nef.rs` (the Nikon Huffman trees and the `nikon_load_raw` decode), `td-photo-core/src/color.rs` (`cam_xyz` construction) | Nikon NEF decoding, camera colour construction | dcraw 9.28, Copyright 1997-2018 by Dave Coffin | dcraw's terms ([LICENSES/dcraw-notice.txt](LICENSES/dcraw-notice.txt), its header): code other than its RESTRICTED (Foveon) functions is "free for all uses"; none of those is used |
| `td-primitives/src/aes_gcm.rs` (the bitsliced AES and GHASH) | constant-time AES and GHASH, translated from `aes_ct64` and `ghash_ctmul64`; the S-box in it is Boyar and Peralta's circuit (eprint 2009/191) | BearSSL, Copyright (c) 2016 Thomas Pornin | MIT ([LICENSES/MIT-BearSSL.txt](LICENSES/MIT-BearSSL.txt)) |
| `td-primitives/src/chacha20_poly1305.rs` (Poly1305's limbs and finish) | the 64/64/3-bit representation and its reduction, after the 64-bit path of `crypto/poly1305/poly1305.c`, expressed here with Rust's 128-bit arithmetic | OpenSSL, Copyright 2015-2021 The OpenSSL Project Authors, the code by Andy Polyakov | Apache-2.0 ([LICENSES/Apache-2.0.txt](LICENSES/Apache-2.0.txt)) |
| `td-primitives/src/mlkem768.rs` (the reductions, NTT constants and CBD) | the structure and names of `fqmul`, `montgomery_reduce` and `barrett_reduce`, the zeta table's centered Montgomery form and the CBD popcount, after the `ref` implementation; td's algorithm text is FIPS 203 | pq-crystals Kyber | CC0-1.0 |
| `td-json/src/lib.rs` (the `json!` macro family) | token-muncher macro | serde_json, by Erick Tryzelaar and David Tolnay | MIT, the arm td takes of serde_json's MIT OR Apache-2.0 ([LICENSES/MIT-serde_json.txt](LICENSES/MIT-serde_json.txt)) |
| `td-widgets/src/vt_render.rs` (`BASE`, the default ink pair, `WORD_DELIMITERS`) | default palette, colours and word delimiters | foot, Copyright (c) 2019 Daniel Eklöf | MIT ([LICENSES/MIT-foot.txt](LICENSES/MIT-foot.txt)) |

## Shipped data

| Where | What | From | Terms |
|---|---|---|---|
| `td-brotli/data/dictionary.bin`, `td-brotli/src/dictionary.rs` | static dictionary and word transform constants | IETF [RFC 7932](https://www.rfc-editor.org/rfc/rfc7932.txt), Appendices A and B, J. Alakuijala and Z. Szabadka | Revised BSD ([IETF notice](td-brotli/data/LICENSE-IETF)) |
| `td-widgets/src/font_data.rs` | font data, converted by td's importer | GNU Unifont 16.0.04 | OFL-1.1 (`td-widgets/assets/unifont-OFL-1.1.txt`, `unifont-COPYING`) |
| `td-unicode/unicode/17.0.0/`, `td-unicode/src/unicode_tables.rs` | Unicode Character Database, and tables generated from it | Unicode, Inc. | Unicode-3.0 (`td-unicode/unicode/17.0.0/license.txt`) |
| `td-x509/src/roots.rs` | names and keys of the CAs in the pinned `cacert.pem` | Mozilla, as curl renders its trust store | MPL-2.0 (https://mozilla.org/MPL/2.0/), as the bundle says; its source form is that file in https://github.com/timmydo/td |
| `td-web/data/wide.bin` | double-width bitmap glyphs (`td-web/data/README.md`) | GNU Unifont 16.0.04 | OFL-1.1 (`td-widgets/assets/unifont-OFL-1.1.txt`, `unifont-COPYING`), jiskan16 glyphs in the public domain |
| `td-charset/data/*.bin`, `td-charset/src/labels.rs` | encoding indexes and labels, generated from `encodings.json` and `indexes.json` (`td-charset/data/README.md`) | WHATWG Encoding Standard | BSD-3-Clause, as source incorporations of the CC-BY-4.0 standard (`td-charset/data/LICENSE-WHATWG`), which the `web` package carries at `files/share/licenses/td-charset/LICENSE-WHATWG` |
| `td-mime/leap-seconds/leap-seconds.list` | leap-second table | IERS, as distributed with tzdata | public domain |
| `td-calendar/src/gregorian.rs` (`days_from_civil`, `civil_from_days`) | the day-count conversions | Howard Hinnant's published algorithms | public domain |
| `td-photo-core/src/camera.rs` (the Nikon Z 8 entry) | black and white levels and the XYZ-to-camera matrix, mode `14bit-compressed` | RawSpeed, `data/cameras.xml` | CC-BY-SA-3.0 (<https://creativecommons.org/licenses/by-sa/3.0/>) |

The programs that embed the Unifont data print its notices with
`--font-license` where they offer that flag (td-dua, td-editor, td-mixer,
td-setup, td-software, td-taskmgr, td-web); td-compositor embeds it and does not
yet.

## Test corpora and fixtures

| Where | What | From | Terms |
|---|---|---|---|
| `td-sh/spec/*.test.sh` except `smoke.test.sh` and `expansion.test.sh` | shell spec tests, unmodified; see `td-sh/spec/README` | Oils (oils-for-unix/oils) | Apache-2.0 ([LICENSES/Apache-2.0.txt](LICENSES/Apache-2.0.txt)) |
| `td-txt/spec/gnu-grep/` | GNU grep 3.11 `tests/` (`spencer1.tests` from Henry Spencer's regex suite, as GNU grep carries it) | GNU grep | GPL-3.0-or-later |
| `td-txt/spec/gnu-sed/` | GNU sed 4.2.2 `testsuite/` (`uniq.inp` and `uniq.good` hold PCRE source, © 1997-2000 University of Cambridge, under the licence it carries in that text; `xemacs.inp` an Automake notice) | GNU sed | GPL-3.0-or-later |
| `td-busd/spec/auth/` | dbus 1.16.2 `test/data/auth` | dbus | AFL-2.1 OR GPL-2.0-or-later ([LICENSES/AFL-2.1.txt](LICENSES/AFL-2.1.txt)) |
| `td-busd/spec/*.conversation` | traffic recorded from dbus-daemon, dbus-send, dbus-monitor and busctl (elogind 255), including generated introspection XML; program output, none of it taken from their source | dbus; elogind | listed for their output, under AFL-2.1 OR GPL-2.0-or-later and LGPL-2.1-or-later |
| `td-vt/spec/vt/libvterm-0.3.3.*` | generated from the libvterm 0.3.3 test suite | libvterm, Paul Evans | MIT (`td-vt/spec/vt/LICENSE.libvterm`) |
| `td-ui/tests/fixtures/us.xkb`, `us-keys.tsv`, `us-types.tsv` | compiled from xkeyboard-config 2.44, and xkbcommon's reading of it | xkeyboard-config | MIT/X11 and HPND-style notices (`td-ui/tests/fixtures/XKB-COPYING`) |
| `td-fido/tests/p256_vectors.txt` (its NIST rows; the rest are OpenSSL output), and the SP 800-38A vectors in `td-fido/src/fido_aes.rs`'s tests | test vectors from NIST's CAVP corpora and SP 800-38A | NIST | public domain (a US government work) |
| the IEEE 1619 XTS-AES vectors in `td-fido/src/fido_aes.rs`'s tests | test vectors from IEEE Std 1619-2007 Annex B, as Linux's `crypto/testmgr.h` also carries them | IEEE | factual test data, reproduced for interoperability testing |
| `engine/tests/fixtures/flathub-*.hex` | OSTree objects captured from Flathub, the Firefox Flatpak's metadata among them | Flathub | each publisher's terms; small, mostly factual metadata |
| `td-primitives/tests/ssh/ed448-rfc8032.txt`, `td-ssh/tests/fixtures/mldsa87-ed448-rfc10073` | Ed448 vectors from RFC 8032 §7.4 and the composite example from RFC 10073 Appendix E | IETF Trust | factual test data, reproduced for interoperability testing |
| `td-ssh/tests/fixtures/mldsa87-p384` and `.sig` | Throwaway private key and SSHSIG from `regress/unittests/sshsig/testdata` at OpenSSH portable commit `ad8bbb13034a59bc04c2f68c4717ca782dbc7cc0` | OpenSSH | generated test data |
| `td-primitives/tests/ssh/mlkem768_acvp.txt` | ML-KEM-768 rows of NIST's ACVP-Server `internalProjection.json` at commit `ad33b3d9504491767f1aa76382464f3b3fa2359e`, converted by `td-primitives/tests/mlkem768_import.py` | NIST | public domain (a US government work) |
| `td-primitives/tests/sntrup761_kat.txt` | five of the hundred sntrup761 known answers in the NTRU Prime round 3 submission, `ntruprime-20201007` | the NTRU Prime submitters | factual test data, reproduced for interoperability testing |
| `td-primitives/tests/ssh/keccak_cavp.txt`, `td-primitives/tests/ssh/mldsa87_acvp.txt`, the `NIST` and `EXTENDED` answers in `td-tls/src/prf.rs`, the `kdfe` rows of `td-tpm/tests/published_vectors.txt` | rows of NIST's CAVP SHA-3, SHAKE, ECC key agreement and TLS files, and of ACVP-Server at the commit above, except TLS's, which `td-tls/DESIGN.md` names by digest; SP 800-38A F.5.5 in `td-primitives/src/aes256_ctr.rs` | NIST | public domain (a US government work) |
| the `kdfa` row of `td-tpm/tests/published_vectors.txt` | the KDFa self-test values in `KdfTestData.h` of the TPM 2.0 reference code at commit `7d540c0251910df2708f504cbeadfc3113f893c8` | Microsoft; Trusted Computing Group | factual test data, reproduced for interoperability testing |
| the inline SSH packet in `td-primitives/src/chacha20_poly1305.rs`; the RFC 2202 and RFC 3686 rows in `td-primitives/src/hmac.rs` and `aes256_ctr.rs` | the worked example of draft-ietf-sshm-chacha20-poly1305-04 Appendix A; test vectors from the RFCs | IETF Trust | factual test data, reproduced for interoperability testing |
| `td-primitives/tests/ssh/poly1305.txt`, in its RFC rows | test vectors from RFC 8439 | IETF Trust | factual test data, reproduced for interoperability testing |
| `td-primitives/tests/ssh/bcrypt_pbkdf.txt` | the OpenBSD `bcrypt_pbkdf` regression vectors, as RustCrypto's `test_vectors.rs` publishes them | OpenBSD | factual test data, reproduced for interoperability testing |
| `td-primitives/tests/ssh/{aes256ctr,chachapoly,hmac_sha1,keccak,mlkem768_openssl,poly1305}.txt`, past any rows above, and `openssh_ed25519_*.txt` | output of OpenSSL 3.5.7 and Python's `hashlib` and `hmac`; three throwaway key files from OpenSSH 10.3's `ssh-keygen`, their passphrases beside them | OpenSSL; Python; OpenSSH | program output, listed for it; factual test data |
| `td-ssh/tests/fixtures/protected_ed25519` | a throwaway key file from OpenSSH 10.3's `ssh-keygen`, passphrase `hunter2`, read by td-ssh's tests | OpenSSH | program output, listed for it; factual test data |
| `td-primitives/tests/wycheproof/` | test vectors converted from Project Wycheproof at commit `d17cc89fa5c8f4f4d378b5385ebf75da5d0926c9` by `td-primitives/tests/wycheproof_import.py` | C2SP/wycheproof | Apache-2.0 ([LICENSES/Apache-2.0.txt](LICENSES/Apache-2.0.txt)) |
| `td-photo/tests/fixtures/nikon_ref.py` | test oracle, transcribed from dcraw 9.28's `nikon_load_raw` | dcraw, Copyright 1997-2018 by Dave Coffin | dcraw's terms (above) |
