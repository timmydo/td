# EasyList and EasyPrivacy

The filter lists `td_adblock::pinned` compiles in (DESIGN.md, "The
pinned lists"), pinned upstream data (TRUST.md, "Pinned upstream
data"): the EasyList authors' published lists, as their repository's
`gh-pages` branch holds them at commit
`129d07ef585a400ffcc649648ade2fd045b54f08` (each list's own header says
`Version: 202612090253`):

- [easylist.txt](https://raw.githubusercontent.com/easylist/easylist/129d07ef585a400ffcc649648ade2fd045b54f08/easylist.txt),
  2151281 bytes, SHA-256
  `9a8111a806f2e0d8b685b31cd1f3ed9d08a018833436d3cbe70e1ac46efc5684`.
- [easyprivacy.txt](https://raw.githubusercontent.com/easylist/easylist/129d07ef585a400ffcc649648ade2fd045b54f08/easyprivacy.txt),
  1528294 bytes, SHA-256
  `b222997c845394ac4a34b66bae899d58c054d6a9cc2058a2db3ac64d625ce51c`.

Upstream publishes no digest. The hashes were computed from those
downloads and cross-checked against a second upstream record: each
file's Git blob ID, as `git hash-object` gives it, equals the one
GitHub's tree of that commit lists
(`https://api.github.com/repos/easylist/easylist/git/trees/129d07ef585a400ffcc649648ade2fd045b54f08`):
`6f35323fe4e56184448b89ee250e7b20a167bf97` for easylist.txt,
`dc0ca625c3b72c54a6182791ec59d7a5a692520f` for easyprivacy.txt.

The files are committed byte for byte, and `src/pinned.rs` compiles them
in. `tests/pinned.rs` holds each to its length and SHA-256 above and
builds their index within `pinned::INDEX_BYTES`. Their licence and
attribution are in `LICENSE-EASYLIST`; td-web's package carries it.

## Moving the pin

The pin moves by the reviewed bump `UPDATING.md` gives ("Filter
lists").
