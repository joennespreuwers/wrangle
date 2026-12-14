# wrangle-mhl

Part of [Wrangle](https://github.com/joennespreuwers/wrangle), a free, open-source offload tool for DITs: it copies
a camera card to several drives at once, verifies every copy against what is
really on the media, writes ASC MHL, and tells you when the card is safe to
format.

ASC MHL v1.0: read, write and verify chain-of-custody histories (`ascmhl/` folders), plus legacy MHL 1.1. Interop is tested against the `ascmhl` reference tool.

To install the tool: `cargo install wrangle`.

Licence: [MPL-2.0](https://github.com/joennespreuwers/wrangle/blob/main/LICENSE).
