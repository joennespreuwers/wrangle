# wrangle-core

Part of [Wrangle](https://github.com/joennespreuwers/wrangle), a free, open-source offload tool for DITs: it copies
a camera card to several drives at once, verifies every copy against what is
really on the media, writes ASC MHL, and tells you when the card is safe to
format.

The offload engine: scan, preflight, copy to many drives at once, uncached verify, crash-safe journal and resume, ASC MHL, and the SAFE TO FORMAT verdict.

How it verifies: [docs/VERIFICATION.md](https://github.com/joennespreuwers/wrangle/blob/main/docs/VERIFICATION.md).

To install the tool: `cargo install wrangle`.

Licence: [MPL-2.0](https://github.com/joennespreuwers/wrangle/blob/main/LICENSE).
