/* Second-stage bootloader layout for the ESP32-S3.
 *
 * The mask ROM copies these sections into RAM and jumps to _start on its own
 * stack. The regions are ESP-IDF's iram_loader_seg and dram_seg (esp32s3
 * bootloader.ld, v5.4): apps keep their static RAM below 0x403CB700 (IRAM) /
 * 0x3FCDB700 (DRAM, the same memory), so loading the app cannot overwrite the
 * running bootloader. IRAM 0x403CB700..0x403D2700 is DRAM 0x3FCDB700..0x3FCE2700;
 * the DRAM region below starts after it, so the two don't overlap.
 */
ENTRY(_start)

MEMORY
{
  iram (RX) : ORIGIN = 0x403CB700, LENGTH = 0x7000
  dram (RW) : ORIGIN = 0x3FCE2700, LENGTH = 0x5000
}

SECTIONS
{
  .text : ALIGN(4)
  {
    *(.literal .text .literal.* .text.* .iram1 .iram1.*)
    . = ALIGN(4);
  } > iram

  /* IRAM only supports 32-bit loads, so constants live in DRAM. */
  .rodata : ALIGN(4)
  {
    *(.rodata .rodata.* .srodata .srodata.*)
    . = ALIGN(4);
  } > dram

  .data : ALIGN(4)
  {
    *(.data .data.* .sdata .sdata.* .dram1 .dram1.*)
    . = ALIGN(4);
  } > dram

  .bss (NOLOAD) : ALIGN(4)
  {
    _bss_start = .;
    *(.bss .bss.* .sbss .sbss.* COMMON)
    . = ALIGN(4);
    _bss_end = .;
  } > dram

  /DISCARD/ : { *(.eh_frame .eh_frame_hdr .xt.prop .xt.prop.* .xt.lit .xt.lit.* .comment) }
}
