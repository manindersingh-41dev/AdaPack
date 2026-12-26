# ACP container version 1

All integer fields are unsigned and little endian.

| Field | Size |
| --- | ---: |
| Magic `ACBLOCK1` | 8 bytes |
| Method ID | 1 byte |
| Block size | 4 bytes |
| Raw block length | 4 bytes |
| Encoded block length | 4 bytes |
| Encoded block data | Encoded block length |

The block length and data fields repeat for each block. A raw block length
of zero marks the end of the blocks. The footer then contains the total
original length as an 8 byte integer and the original SHA-256 as 32 bytes.

Method IDs are 0 for store, 1 for zlib, 2 for Zstandard and 3 for bzip2.
Each encoded block is an independent stream. The decoder checks block
lengths, total length, SHA-256 and the absence of trailing data.
The format does not store the original filename.
