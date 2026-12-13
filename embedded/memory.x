/* ARM MPS2 AN386 (Cortex-M4F), as QEMU emulates it: 4 MiB of code SRAM at 0, 4 MiB of
   data SRAM at 0x20000000. Far more than a controller has; the budgets in src/main.rs are
   what holds the firmware to a controller's size, not these lengths. */
MEMORY
{
  FLASH : ORIGIN = 0x00000000, LENGTH = 4M
  RAM   : ORIGIN = 0x20000000, LENGTH = 4M
}
