# wrangle-io

Part of [Wrangle](https://github.com/joennespreuwers/wrangle), a free, open-source offload tool for DITs: it copies
a camera card to several drives at once, verifies every copy against what is
really on the media, writes ASC MHL, and tells you when the card is safe to
format.

Platform I/O: uncached reads (F_NOCACHE, O_DIRECT, FILE_FLAG_NO_BUFFERING), full flushes, renames that never overwrite, and physical drive identity (which copies are really on separate drives).

To install the tool: `cargo install wrangle`.

Licence: [MPL-2.0](https://github.com/joennespreuwers/wrangle/blob/main/LICENSE).
