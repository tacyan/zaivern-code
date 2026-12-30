# Linux accessibility compatibility patch

The egui 0.29 / accesskit_winit 0.22 interface uses accesskit 0.16.
To retain Linux screen reader support without the obsolete D-Bus stack,
we patch two crates under the upstream MIT license (included in each directory).

- Source: AccessKit commit 02cf1aa5dda9cb4d97ef7bbab486c039c35960a8,
  crates.io accesskit_unix 0.12.3 and accesskit_atspi_common 0.9.3.
- Use atspi 0.25, atspi-common 0.9, zbus >=5.19.2 (5.x) and zvariant >=5.15.2 (5.x).
- Adapt the bus and object ID code from accesskit_unix 0.14.0
  (bcc70d9e1d1da545f3d1711226db5fb522dbabd3) to the existing event set.
  The newer Selection interface is absent from this version of the node API.
- Keep uuid at 1.26.1 in Cargo.lock for Rust 1.88 compatibility.

Remove both overrides when the GUI stack uses patched zbus and zvariant
natively. Check cargo tree, cargo deny, the MSRV build and Linux AT-SPI
activation before shipping changes to these adapters.
