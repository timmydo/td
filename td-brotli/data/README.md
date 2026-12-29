# Brotli data

The byte dictionary and word transformations are the constants in
IETF [RFC 7932](https://www.rfc-editor.org/rfc/rfc7932.txt), Appendices
A and B, J. Alakuijala and Z. Szabadka, July 2016.

| File | Bytes | SHA-256 |
|---|---:|---|
| `https://www.rfc-editor.org/rfc/rfc7932.txt` | 389979 | `394abd1879e016f4eac89512c2acaf92f7b2d67feb8ab58b6b118c213be07146` |
| `dictionary.bin` | 122784 | `20e42eb1b511c21806d4d227d07e5dd06877d8ce7b3a817f378f313653f35c70` |

To reproduce the dictionary, take each line in Appendix A whose
trimmed text consists of 64 hex digits. Concatenate those lines in
order and decode each successive pair as one byte. The RFC's CRC-32
is `5136cb04`. The 121 transformation entries in `src/dictionary.rs`
use the operation numbers from Appendix B and its byte strings in
ID order. Their 648-byte check representation has CRC-32 `3d965f81`.
Tests check both CRCs, the dictionary SHA-256 and the three context
classes against the RFC's lookup table CRCs. The build reads only
the committed bytes and constants.

Carry [LICENSE-IETF](LICENSE-IETF) with binary distributions using
these data. [IETF Trust Legal Provisions 5.0 §4](https://trustee.ietf.org/documents/trust-legal-provisions/tlp-5/)
supplies the Revised BSD license and explains the name correction
from “Simplified BSD” in the RFC notice.
