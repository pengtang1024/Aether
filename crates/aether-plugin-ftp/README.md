# aether-plugin-ftp

First-party FTP download plugin.

## Implemented

- `ftp://` and explicit `ftps://` URLs with username/password (percent-decoded)
  and anonymous default; FTPS uses rustls with Mozilla roots.
- Probe with `SIZE`; filename from the URL path.
- Binary-mode `RETR`, resume with `REST` based on the existing staging file
  length.
- Pause/resume/cancel checks while streaming.
- SHA-256 verification and Host-granted staging only.

## Limitations

- FTPS uses the system-independent Mozilla root set; custom CAs/mTLS are not
  supported yet.
- No proxy, active mode, MLSD, or multi-connection segments; FTP servers usually
  serialize one data connection.
- Resume consistency is checked with `MDTM`, treated as an opaque equality
  token: the remote modification time must match the value stored in the
  resume state before the staging prefix is reused. A same-size remote change
  with a different MDTM restarts the download from zero. Servers that do not
  support MDTM (or legacy state without a token) disable resume entirely and
  download from zero, with a warning log. MDTM has 1-second precision, so a
  same-size replacement within the same second cannot be detected. This is a
  pre-download consistency check, not a content guarantee: SHA-256 verification
  remains the only strong integrity check.
