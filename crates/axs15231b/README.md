# axs15231b (vendored)

Driver for the AXS15231B QSPI LCD controller and its touch panel, as fitted to the Guition
JC3248W535 (ESP32-S3, 320×480).

Vendored from [axs15231b-esp-hal](https://gitlab.com/omegastareu/axs15231b-esp-hal) 0.5.2
(crates.io), licensed MIT OR Apache-2.0, because that release pins esp-hal `~1.1.0` and this
workspace uses esp-hal 1.2. Changes from upstream:

- builds against esp-hal 1.2;
- the optional `embedded-touch` conversion is left out.

The original README, with the board's pinout and the controller's quirks, is in the crate
source on crates.io and GitLab.
