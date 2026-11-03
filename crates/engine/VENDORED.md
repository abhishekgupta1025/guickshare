# Vendored engine

This crate is the Quick Share protocol engine (`rqs_lib`) vendored from
[open-quickshare](https://github.com/ignotusbucius/open-quickshare) at commit
`fb9c8f9502e5313e3d788aa3498659773ef12d28` (`core_lib/`).

Lineage: [rquickshare](https://github.com/Martichou/rquickshare) by Martichou,
the `ble-receiver` work by martinalderson, nozwock's fixes, and ignotusbucius's
BLE / Wi-Fi Direct / hotspot transport stack. Licensed GPL-3.0 (upstream grants no "or later" option, so this stays GPL-3.0-only).

Removed from the vendored copy: JS/TS bindings, examples, `core_bin`.
