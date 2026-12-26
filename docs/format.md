# Adapack archive format (ACDIR version 1)

An Adapack (`.apak`) archive contains one directory tree. The `ACDIR001`
signature is retained for compatibility with existing archives. Integers are unsigned and
little-endian. The archive starts with the eight ASCII bytes `ACDIR001`.

Each entry starts with a one-byte tag. A tag of 1 denotes a directory and
a tag of 2 denotes a file. Both are followed by a four-byte UTF-8 path
length, the path bytes and a four-byte Unix permission value. Paths are
relative to the source root and use `/` between components. The root
directory itself is not an entry for the single-folder command. When using
multiple inputs, each input is stored as a top-level directory entry under
its basename or its explicitly supplied archive name.

A file entry additionally contains an eight-byte original length, an
eight-byte ACP stream length and that many bytes of ACP data. The ACP
stream contains its own block framing and SHA-256 footer. See
[the ACP format](acp-format.md).

A zero tag terminates the archive. No bytes may follow it. Directory entries
precede their children. The reader rejects duplicate paths, missing parents,
empty components, dot components, backslashes, colons and NUL characters.
Paths must be valid UTF-8 and at most 65,535 bytes long. Permission values
must fit within the low nine bits.

Packing stores directories before files and writes files in stable scan
order. The writer streams file data into the archive and seeks back to fill
in the compressed length. The extractor requires a new destination directory. It restores
permission bits on Unix and does not preserve timestamps, ownership,
symbolic links or hard-link relationships. A failed extraction can leave
partial output.
