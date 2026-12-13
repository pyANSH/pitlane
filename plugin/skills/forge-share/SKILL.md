---
name: forge-share
description: Share a running app through Forge with the user's own devices, a named person, or anyone with a link. Use when the user asks to share, show, send or open an app on another device or for someone else.
---
<!-- forge-managed:forge-share (Forge updates this file; remove this line to keep your own copy) -->

# Sharing a running app with Forge

Use Forge's MCP tools. Never run `tailscale` yourself, and never start your own tunnel. `share` and `close_share` are in
Forge's tool list; `share_targets` is behind `more` (`more {tool: "share_targets", args: {}}`).

1. Call `share_targets` through `more`. It says what this computer can do, which devices are known, and what is already shared.
   If `canShareInternal` is false, tell the user its `setup` text and stop.
2. Pick the narrowest kind that does what the user asked:
   - `internal`: their own devices on their tailnet. This is the default.
   - `person`: one named person, over the internet. Needs `recipient`. Use it when they name someone.
   - `external`: a public link anyone can open. Only when they ask for that explicitly.
3. Call `share` with `projectId`, `service`, `kind`, and `hours` for `person` or `external`.
4. Give the user the result:
   - `internal` or `external`: the `url`.
   - `person`: the `inviteUrl`, and tell them the access code is in the Forge window on the app's Sharing tab. They send the
     code separately from the link. You never see the code, so never ask for it or make one up.
5. To end a share, call `close_share` with its `id`.

An internal link works for every device on the user's tailnet. Choosing a device doesn't limit who can open it. If they
need to restrict access, use `person`.

A service locked internal only never goes on the internet. Report that and don't try to work around it.
