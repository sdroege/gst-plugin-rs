# SVQ3 over RTP

SVQ3 (Sorenson Video 3, fourcc `SVQ3`) is Apple's proprietary video codec.
Its RTP payload format has no RFC; what follows is the de facto format,
wire-compatible with FFmpeg and GStreamer's `rtpsv3vdepay`, and covers
everything a transport element needs. Codec internals belong to the
decoder.

## 1. Payload header

Every RTP payload begins with a two-byte payload header:

```text
 0                   1
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|0|C|S|E|0|0|0|0|B|R|R|R|R|R|R|R|
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

* `C` (0x40): configuration payload (§3).
* `S` (0x20): the payload carries the first byte of a picture.
* `E` (0x10): the payload carries the last byte of a picture.
* `B`: the payload begins at a slice boundary; a receiver MAY ignore it.
* Reserved bits are zero on send and ignored on receive.

`C` excludes `S` and `E`: a configuration payload carries no picture data,
and a picture payload carries no configuration. Payloads violating either
rule are discarded.

## 2. Framing

A coded picture is a contiguous run of RTP packets sharing one RTP
timestamp: the first payload has `S`, the last has `E` and the RTP marker
bit. A picture is complete on `E` or on the marker bit. Concatenating the
payloads in sequence-number order reproduces the QuickTime sample verbatim:
payloads are raw byte ranges of the picture and fragment boundaries are
arbitrary byte offsets.

A picture with a gap in its sequence numbers is dropped whole: SVQ3 offers
no resynchronisation point inside a picture, so a truncated picture must
never reach a decoder. Resynchronisation happens on the next `S`.

## 3. Configuration payload and the SEQH record

A payload with `C` set carries the SEQH codec configuration record: the
whole record, in a single RTP payload, with no framing beyond the payload
header. It may arrive at any time and applies to all pictures that follow.
It carries no media and must not advance the playout timeline. Nothing is
decodable without a configuration; picture data received before any
configuration is dropped.

The SEQH record is a bit string (fields MSB first):

```text
seqh() {
    size_code     3 bits   /* 0..6: predefined size, 7: explicit */
    if (size_code == 7) {
        width    12 bits
        height   12 bits
    }
    halfpel       1 bit    /* half-pel motion vectors may occur */
    thirdpel      1 bit    /* third-pel motion vectors may occur */
    unknown       4 bits
    low_delay     1 bit    /* 1: no B-pictures; 0: B-pictures may occur */
    unknown       1 bit
    stop_bit_and_data()
    has_watermark 1 bit
    if (has_watermark) {
        ...                /* logo dimensions and a deflate-compressed logo
                              image, to the end of the record */
    }
}
```

Predefined sizes by `size_code`:

| code | 0 | 1 | 2 | 3 | 4 | 5 | 6 |
|---|---|---|---|---|---|---|---|
| size | 160x120 | 128x96 | 176x144 | 352x288 | 704x576 | 240x180 | 320x240 |

Only the dimensions concern a transport element; the rest of the record is
the decoder's and is passed through verbatim. A watermark record embeds
the logo image and can therefore be several kilobytes — configuration
payloads are not limited to the path MTU.

`low_delay = 1` guarantees that no B-pictures occur; `low_delay = 0`
permits B-pictures but does not promise them.

Inside QuickTime sample descriptions — and in the `codec_data` caps field —
the record appears in atom framing: the four bytes `"SEQH"`, a big-endian
32-bit record length, then the record.

## 4. Slice layer and picture type

A picture consists of one or more slices:

```text
slice() {
    header      8 bits   /* version in bits 1-0, length width L in bits 6-5 */
    length      8*L bits /* payload size S, big-endian */
    payload     S bytes  /* stored rotated */
}
```

`L = (header >> 5) & 3` is 1, 2 or 3, and `header & 0x9F` must be exactly
1 or 2. The stored payload is rotated: its first `L-1` bytes are moved to
the end, so the first payload byte sits at `payload[L-1]` of the stored
bytes (`L = 1` is the identity). Bytes past the end of the last slice's
payload are ignored.

The first payload field (after un-rotation) is `slice_id`, an interleaved
unsigned Exp-Golomb code: the code of `v` is `v+1` in binary with a `0`
inserted before every data bit after the leading one
(`0 -> "1"`, `1 -> "001"`, `2 -> "011"`; different from the H.264 `ue(v)`
code). It gives the picture type: `0` = P, `1` = B, `2` = I. Legal ids fit
in the first three bits of the first payload byte: `1xx` is P, `001` is B,
`011` is I; any other code is invalid and the picture type is unknown. A
decoder must not expect `slice_id` to be constant across the slices of one
picture; the leading slice decides.

In watermark streams the codec XORs a checksum of the logo into bytes 1-4
of every slice payload. Byte 0 is untouched, so `slice_id` stays readable.

B-pictures are never used as references by the decoder.

## 5. Timing and ordering

The RTP clock is 90 kHz and timestamps carry presentation time. A stream
using B-pictures delivers pictures in decode order, so timestamps are not
monotonic; a depayloader still delivers in arrival order and must not
reorder.

The payload type is dynamic. The de facto SDP encoding name is
`X-SV3V-ES`; `X-SORENSON-VIDEO`, `X-SORENSONVIDEO` and `X-SorensonVideo`
also occur in the wild.
