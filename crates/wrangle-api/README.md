# wrangle-api

Part of [Wrangle](https://github.com/joennespreuwers/wrangle), a free, open-source offload tool for DITs: it copies
a camera card to several drives at once, verifies every copy against what is
really on the media, writes ASC MHL, and tells you when the card is safe to
format.

The daemon API: JSON-RPC types, the JSON Schema and a client. Frozen since 1.0 and only extended since (now 1.3), checked in CI against every frozen version. Generated Swift types are in the repository (`macos/WrangleAPI`).

Reference: [docs/API.md](https://github.com/joennespreuwers/wrangle/blob/main/docs/API.md).

To install the tool: `cargo install wrangle`.

Licence: [MPL-2.0](https://github.com/joennespreuwers/wrangle/blob/main/LICENSE).
