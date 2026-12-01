# sabr

Sans-IO building blocks for Youtube's SABR streaming protocol.

This crate implements UMP framing for SABR responses and the Protobuf message definitions used in SABR requests and responses.

It performs no networking, does not fetch or resolve player responses, and does not mint PO tokens. The caller is responsible for providing the required session data and handling transport.

The Protobuf definitions are based on the reverse-engineered protos from [LuanRT/googlevideo](https://github.com/LuanRT/googlevideo) (MIT).

Licensed under the MIT license.