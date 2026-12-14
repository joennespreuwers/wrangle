# wrangled

Part of [Wrangle](https://github.com/joennespreuwers/wrangle), a free, open-source offload tool for DITs: it copies
a camera card to several drives at once, verifies every copy against what is
really on the media, writes ASC MHL, and tells you when the card is safe to
format.

The daemon: runs offloads, serves the JSON-RPC API to the CLI and apps, and writes reports. Installed with the `wrangle` crate (`cargo install wrangle`); the CLI starts it on first use.

API: [docs/API.md](https://github.com/joennespreuwers/wrangle/blob/main/docs/API.md).

To install the tool: `cargo install wrangle`.

Licence: [MPL-2.0](https://github.com/joennespreuwers/wrangle/blob/main/LICENSE).
