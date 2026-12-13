# VoidVideo Projector Control Plugin

Open-source projector control plugin (`net.voidvideo.projector_control`) for
VoidVideo, built on [`display-control`](https://github.com/voidvideo/display-control)
and the public [`voidvideo-plugin`](https://crates.io/crates/voidvideo-plugin) SDK.

Licensed under **LGPL-3.0-or-later** (see `COPYING.LESSER` and `COPYING`).

## Current scope

- **Backends:** JVC D-ILA (`jvc`) and Vivitek DH4665Z-BK (`vivitek`) over TCP.
- **Discovery:** Bounded JVC SDDP discovery (`239.255.255.250:1902`) with a
  popup dialog in VoidVideo's **Display Settings -> Projector Control** menu.
- **Connection & status:** Read-only identity, catalog/model, firmware, and
  live power-state queries.
- **Power control:** Explicit Power On and Power Standby commands reporting
  protocol acknowledgment without fabricating completion state.

## Building standalone

```sh
cargo test
cargo build --release
```

To test a custom local rebuild inside an existing VoidVideo installation without
modifying the managed `components/` release inventory, package your rebuilt
shared library with VoidVideo's SDK packager and place it under:

```text
<voidvideo-install>/plugins/net.voidvideo.projector_control/
```

VoidVideo loads verified packages from `plugins/` ahead of `components/`.
