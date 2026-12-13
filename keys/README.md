# Committed update public keys

`update-current.pub` is the public half of the key that signs releases today. `update-next.pub` (when it exists) is
the public half of the key held in reserve. Both are compiled into every build as trusted keys, so they live here, in
the repository, where a change shows up in review, and not only in `~/.config/forge/`, where any program running as the
owner can write.

`scripts/package.sh` and `forge-release manifest` refuse to build or sign when the signing key's public half is not
`update-current.pub`, when `update-current.pub` is not a key the earlier release installed on the build machine
trusts, or when `update-next.pub` has no valid `update-next.pub.sig` (the current key's signature, made by
`forge-release accept-next` at a terminal). Builds take the keys from this folder, never from the config folder.

Changing a key takes rotation, not just a commit (docs/RELEASE-KEY.md). These are public keys only; no
private key is ever stored here.
