# Patches to steam-vent 0.5.0

This is a copy of [steam-vent](https://codeberg.org/steam-vent/steam-vent) 0.5.0 (MIT license,
Robin Appelman) with these changes for Steam Idler:

- `connection/filter.rs`: when the socket closes, all pending listeners are dropped and a
  cancellation token fires (`Connection::closed()`, `Connection::is_closed()`).
- `connection/mod.rs`: `Connection::close()` signs out and closes the socket;
  `Connection::access_with()` signs in with a refresh token and custom logon fields.
- `session.rs`: `LogonOptions` (logon id, machine name, OS type) for the logon message.
- `auth/flow.rs` (new): QR code sign-in, password sign-in with Steam Guard codes driven by the
  app's own UI, and `steam_id_from_jwt`.
- `transport/websocket.rs`: TLS session keys are no longer written to `SSLKEYLOGFILE`.
- Examples, CI files and dev-dependencies were removed.
