# Changelog

## 0.2.1

- Add the `fault-injection` feature for testing PD analysers and partners:
  `transmit_with_corrupt_crc` sends an SOP message with its CRC inverted (no
  JAM_CRC token), and `transmit_cable_reset` writes the Cable Reset ordered
  set as FIFO tokens. Neither is for production sinks. Checked on a Pinecil
  V2 with a KM003C between it and a 28 V EPR source: the source acknowledged
  none of the corrupt frames, and the meter recorded each Cable Reset three
  times (the PHY's automatic retries).

## 0.2.0

- Name packet sizes, FIFO tokens, header fields and driver timing budgets.
- Decode the single status/IRQ burst with generated register fieldsets.
- Share initialization and CC configuration across the existing constructors.
- Separate I2C transport and packet coding, and remove unused formatting macros.
- Preserve one FIFO read per control frame and two per data frame, including
  GoodCRC filtering and hardware retry handling.
- Add regression coverage for all object counts, TX wire coding, CC orientation
  and initialization errors; add CI for feature combinations, embedded targets,
  documentation and the packaged crate.
- Document the datasheet/specification decisions and remove the obsolete TODO.

### Breaking changes

- `FusbError` adds `UnsupportedVersion(u8)` and `NoCcDetected`; exhaustive matches
  need to cover these variants.
- Constructors reject a missing CC source instead of silently selecting CC2.
