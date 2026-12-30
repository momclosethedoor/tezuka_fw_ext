# PRD1 · Nano integration

Test build from PRD1-RAM.zip (SHA-256 04677b09939a84347b5bb5e88918d71ad6552cfb68d4085f338e4f47c59f9ba0).
The native .bit wraps the 1,138,572 byte configuration recovered from the
little-endian RAM image. Payload SHA-256 ef950f6e5ff23dcb456ec3c09015b494f33d3a3e24de8731b02fa53e6fb959cd.
FPGA HP0 writes only into the dedicated 128 KiB coherent arena of obs_dma.
The module can expose CAP2 independently. Check capabilities.prd1 before use.

POST /api/system/products uses the existing HTTP endpoint of the ARM agent.
Copy boot, generation and map_version from the running scan. Set request to
a nonzero numeric request ID. Pass an immutable sources array of {id,hz}
with 1 to 128 distinct IDs, tx_order 2..5 and sets (1 single/image, 2 TX,
4 two-source, 7 all). windows contains 1..12 {position,first,end} objects
in RF Hz, each inside one current half-open RF lobe. Split across DC.
sources.length squared times windows.length must not exceed 16384.
The service derives the actual RX, PLL, tone, LO, multiplier and side.
No frequency retuning or scheduling of FIELD/CAP2 jobs is involved.

HTTP 200 is a JSON line followed by exactly sum(counts)*16 bytes, in
window order. Check format prd1-le16, boot, generation, map_version, request,
sources and windows against the original request and the still-live map.
arm_us includes ioctl and compaction time. Discard a stale or partial batch.
HTTP 409 means busy, stale, invalid geometry, hardware error or response
over 256 KiB. No partial success. Fall back to the local solver.

Python struct <QBBBBbbbb per record

* Y in Hz, source index i, index j (zero for a single source), path, basis
* signed a, signed b for pairs or r for singles, signed n for TX or k otherwise, negative-Z flag
* Path 0..7 = source, harmonic, image, TX RF, TX IF, RF pair, converted pair, IF pair
* Basis 0..5 = none, PLL, tone, LO, M·PLL, M·tone

The response omits DC and exact parent identities. Keep distinct paths for
coincident outputs. Consumers own amplitude tests, confirmation, width and
mask expiry. Validate on hardware under simultaneous VIEW, FIELD, CAP2
and IQ loads before accepting this prototype for deployment.
