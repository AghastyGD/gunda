# sabr

Sans-IO building blocks for YouTube's SABR streaming protocol.

- `ump`: reads and writes the UMP framing of SABR responses.
- `proto`: the Protobuf messages of SABR requests and responses.
- `session`: fetches one video and one audio format. It rewrites a request
  captured from a player for each round trip, reads the response parts, and
  resumes from the segments a caller already stored.

The crate performs no networking, does not fetch or resolve player responses,
and does not mint PO tokens. The caller provides a request the player sent and
handles transport. `examples/download.rs` shows a complete download loop.

The Protobuf definitions are based on the reverse-engineered protos from
[LuanRT/googlevideo](https://github.com/LuanRT/googlevideo) (MIT).

Licensed under the MIT license.
