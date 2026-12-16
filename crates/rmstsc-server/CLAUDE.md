# rmstsc-server: easy to get wrong

Loaded in addition to the root `CLAUDE.md` when working in this crate.

- `rmstsc-server` must run in the user's interactive desktop session; from
  SSH (session 0) Direct3D 11 and the encoder work but screen capture does
  not. On `nuck10` (no keyboard) the session is moved to the console with
  `tscon` and the server started there by a scheduled task
  (`docs/reference.md`).
- Windows refuses Desktop Duplication with access denied both while the
  display is asleep and while a secure desktop (lock screen, UAC) is in
  front. `SendInput` fails with "Access is denied" while a lock screen,
  screen saver or UAC prompt takes the input: the injection test then
  prints SKIPPED (only then; with the session's own desktop in front a
  refusal fails it), the wake test passes without a word.
- mstsc takes AVC420, so it gets H.264 from our server; the bitmap path is
  exercised with mstsc only with the server's `--no-h264`.
- The server's `Server` is not `Send`: it runs on a current-thread runtime.
