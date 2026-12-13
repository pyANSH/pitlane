# The release signing key

Every Forge build trusts one or two public keys compiled in (`FORGE_UPDATE_KEY`, and optionally
`FORGE_UPDATE_KEY_NEXT`). A release is a list of files signed with the matching private key; whoever holds that key can
ship code to every paired computer. The private key therefore lives only on the build PC, encrypted, and is only ever
opened by `forge-release` at a terminal.

## What the file looks like

`~/.config/forge/update-ed25519.key` (or the path in `FORGE_UPDATE_KEY_FILE`), mode 600. Encrypted form:
`forge-key-v1:<rounds>:<salt>:<nonce>:<ciphertext>` (PBKDF2-HMAC-SHA256, 600,000 rounds, then ChaCha20-Poly1305). The
passphrase is typed with echo off straight into the terminal (`/dev/tty`). It is never an argument, an environment
variable or a pipe, so a script or an agent can't hand it in. An old plain hex file still works but prints a warning
every time until it is converted.

## Owner steps (once, at a terminal on the build PC)

1. Back up the key file somewhere offline first (a copy of the plain file, while it is still plain, is fine for now).
2. `cargo run --no-default-features --features release-tool --bin forge-release -- encrypt-key`
   Pick a passphrase of at least 12 characters, type it twice. The tool encrypts the same key, reads it back to check
   it gives the same public key, then replaces the plain file with one rename. No installed Forge needs anything: it is
   the same key.
3. Delete every other copy of the plain key (old backups, other folders). The tool can't reach those.
4. Next time `scripts/package.sh` runs it asks for the passphrase (twice: once for the public key, once to sign).

`scripts/package.sh` and `forge-release manifest` refuse to sign when `git status --porcelain` is not empty, and the
signed list records the commit it was built from.

## Rotation: the next key

Builds can carry a second public key so a leaked signing key can be replaced over the update channel.

1. Make it: `forge-release next-key` (asks for a passphrase, writes `update-next-ed25519.key` and its public half
   `update-next-ed25519.pub` beside the main key, prints the public half).
2. Copy the public half to `keys/update-next.pub`, then run `forge-release accept-next` at a terminal: it shows the key,
   asks you to type yes and for the **current** key's passphrase, and writes `keys/update-next.pub.sig` (the current
   key's signature of the next one). Commit both files. Without a valid `.sig`, `scripts/package.sh` and
   `forge-release manifest` refuse, so a next key committed by anyone else never gets into a build.
3. `scripts/package.sh` builds with `FORGE_UPDATE_KEY_NEXT` set from `keys/update-next.pub`. A release **built with
   both keys** is what makes rotation possible, so do this before you need it.
4. If the main key leaks: the next key becomes `keys/update-current.pub` (and the key file `update-ed25519.key`).
   The build checks that `keys/update-current.pub` is a key the earlier release installed on this machine trusts
   (its current or next key, read from the installed `forge` binary, or `FORGE_PREVIOUS_RELEASE`), so this is the only
   way the current key can change. Make a fresh next key and `accept-next` it before packaging.
5. Computers that only carry the leaked key can't be rescued by an update. They need a manual install.

Agents are kept away from these files by the hook (`.config/forge/`, `*-ed25519.key`, `FORGE_UPDATE_KEY_FILE`). The
hook is advice; the real protection is that the key is encrypted and the passphrase never leaves your head.

## Committed public keys

The public keys a build trusts live in the repository: `keys/update-current.pub` and, once you made and accepted a
next key, `keys/update-next.pub` with `keys/update-next.pub.sig`. `scripts/package.sh` builds with those, and stops
before the long builds (`forge-release check-keys`) when the signing key's public half is not `update-current.pub`,
when `update-current.pub` is not a key the earlier release on this machine trusts, or when `update-next.pub` has no
valid signature by the current key. `forge-release manifest` checks the same before it signs. So a commit alone (an
agent's included) can't change which keys a build trusts: the current key changes only by rotation, the next key only
with the current key's passphrase. A plain (unencrypted) signing key is still accepted, with a warning; with one,
`accept-next` needs no passphrase, only a terminal, so encrypt it (`forge-release encrypt-key`).
