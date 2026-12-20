# Signed updates

A background part installs an update only if a **release manifest signed by the publisher**
names exactly that file. The manifest is plain JSON, and the same text works however the file
arrives. A window sends it with the file today, and downloads from GitHub Releases can
check the same `vilicus-release.json`.

The published mark inside an exe is just text. Anyone can build
an exe that carries it. Before signing, any machine allowed to send an update could install any
code it built. Now it can only pass on builds the publisher signed.

## What is checked

When a window offers a file (`update_begin`), the background part checks all of this before it
writes a byte:

1. The offer carries a manifest. Offers from windows older than signed updates carry none and
   are refused.
2. The manifest is signed by one of the publisher keys compiled into the **running** build
   (`crates/release/publisher-keys.txt`). A build with no key compiled in takes no updates.
3. The manifest is well formed (format 1, a valid build id, known platforms, lowercase SHA-256,
   one file per platform).
4. The manifest names a Windows file for this machine's processor type, for the offered build,
   with the offered size and SHA-256.

After the last piece arrives, the existing checks run as before: size, hash, build id, published
mark, processor type, newer than the running build and not failed here before. The file's
measured size and hash are then checked against the manifest a second time. Install, the
watcher and rollback are unchanged.

A window offers a file only when a manifest next to it (`vilicus-release.json` in the same
folder) is signed by a key the window trusts, names that build and processor type, and matches
the file's size and hash. Otherwise it looks for the next-newest candidate.

## Format

`vilicus-release.json` is an envelope:

```json
{
  "format": "vilicus-release-1",
  "payload": "<base64 of the manifest's JSON bytes>",
  "signatures": [
    { "key": "<key id>", "sig": "<base64 of a 64-byte Ed25519 signature>" }
  ]
}
```

The manifest inside `payload`:

```json
{
  "format": 1,
  "build": "20261209T120000Z-abcdef1",
  "files": [
    { "os": "windows", "arch": "arm64", "name": "vilicus.exe", "size": 123, "sha256": "<64 lowercase hex>" },
    { "os": "windows", "arch": "x64",   "name": "vilicus.exe", "size": 456, "sha256": "…" },
    { "os": "linux",   "arch": "x64",   "name": "vilicus",     "size": 789, "sha256": "…" }
  ]
}
```

- Each signature is Ed25519 over the bytes `vilicus release manifest v1\n` followed by the
  decoded payload, exactly as stored. Readers never re-serialise the manifest before checking it.
- A key id is the first 16 lowercase hex digits of the SHA-256 of the raw 32-byte public key. A
  public key is written `ed25519:<base64 of 32 bytes>`.
- A reader accepts the envelope if at least one signature names a trusted key and is valid. It
  ignores signatures by keys it doesn't know, which allows rotating keys. A signature by a
  trusted key that doesn't verify rejects the whole envelope.
- Envelopes larger than 64 KiB are rejected.
- `os` is `windows` or `linux`, and `arch` is `arm64` or `x64`.

**This format is a cross-version contract, like protocol version 1.** Other builds read what
this one writes:

- the envelope and manifest fields and their meaning;
- the domain string;
- the key id rule;
- the `ed25519:` key text;
- the file name `vilicus-release.json`.

Add fields only in a way older readers ignore. A different signing scheme needs a new
`format`, and builds that don't know it refuse it.

## Publishing

### One-time key setup (the maintainer)

1. Make a key on a trusted machine:

   ```powershell
   cargo run -p vilicus-release -- keygen --secret-out $HOME\vilicus-signing.key
   ```

   This prints the public key and writes the secret key to the file. It never overwrites an
   existing file.
2. Add the printed public key as a line to `crates/release/publisher-keys.txt` and merge it.
   Only builds made from then on trust it.
3. Store the secret:
   - for local publishing, keep the file outside the repository (back it up offline);
   - for the release workflow, add its content as the repository secret `VILICUS_SIGNING_KEY`
     (`gh secret set VILICUS_SIGNING_KEY < $HOME\vilicus-signing.key`).

### Every release

- **Local:** `.\scripts\build-release.ps1 -Publish -SigningKeyFile $HOME\vilicus-signing.key`
  (or set `VILICUS_SIGNING_KEY`).
  1. The script refuses to start without a key.
  2. It builds and signs one manifest for every exe it built.
  3. It checks the manifest against the keys in `publisher-keys.txt`, and fails if the key isn't
     one of them.
  4. It copies the manifest into each `dist\<arch>\`.
- **GitHub (tag `build-…`):** the `sign` job of `release-build.yml` runs after the three
  packages are built.
  1. It signs one manifest naming the Windows x64, Windows ARM64 and Linux x64 binaries.
  2. It checks the manifest the same way.
  3. It adds the manifest to each archive and uploads it beside them (artifact
     `signed-release`).
  4. Without the secret, the job fails.

Check any manifest by hand:

```powershell
cargo run -p vilicus-release -- verify dist\x64\vilicus-release.json --file windows/x64=dist\x64\vilicus.exe
```

### Rotating or revoking a key

- **Rotating:** add the new public key next to the old one and publish a build signed with the
  old key, so machines learn the new key. Then sign with the new key, and later remove the old
  key.
- **Revoking (a leaked key):** remove the key from `publisher-keys.txt` at once and publish a
  build signed with a remaining key. Machines still running a build that trusts the leaked key
  accept builds signed with it until they update.

## Moving to signed updates

Moving from builds that don't check signatures:

- **Older background parts** don't know the `manifest` field. They ignore it and install as
  before, so a newer window can still update them. After that update they check signatures.
- **Older windows** send no manifest. Newer background parts refuse their offers with a reason
  that says so.
- **Newer windows** offer only signed builds, also to older background parts.
- **The first signed build** has to reach each machine either from a newer window or by hand.
  After that, updates are signed end to end.
- **A build with no publisher key compiled in** (an empty `publisher-keys.txt`) refuses every
  update. Its window offers nothing.

## Install and rollback

- **After an install,** the background part writes the manifest it received next to the
  installed exe. This computer's window can then pass the build on.
- **If the update fails and is rolled back,** the watcher puts the last good exe back. The
  failed build's manifest stays next to it, but it names another build, so windows don't offer
  the restored exe on its strength. The next install replaces the manifest.
- **A manifest that can't be written** is logged. The build still runs; it just isn't offered
  from that machine.

## Code and tests

- **The format, signing and verification:** `crates/release`, with unit tests and the
  `vilicus-release` tool. `tests/cli.rs` covers publishing with test keys.
- **Receiving:** `crates/helper/src/update.rs`. `crates/helper/tests/receiving.rs` covers
  accepting, every refusal, the build without keys, the manifest kept after an install, and
  rollback.
- **Sending:** `crates/client/src/update.rs`. `crates/client/tests/sending.rs` covers what a
  window offers.
- **Across versions:** `crates/protocol` tests that `update_begin` with and without a manifest
  is read across versions.
- **Test keys:** tests use only fixed test keys (`vilicus_release::testing`), never the
  publisher's.
