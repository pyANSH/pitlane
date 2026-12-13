# Local domains

Names like api.myapp.localhost instead of ports, over HTTP and HTTPS (a local certificate authority).

Plan: PLAN-v5 §11 ("No config, no URLs"). Code: `src/packages/local_domains/` (the proxy in `proxy.rs`, the CA in
`ca.rs`, TLS in `tls.rs`).

## Needs

Nothing. Browsers send every `*.localhost` name to this computer on their own: no hosts file, no DNS.

## What it adds

- **A name per service with a port**: `<service>.<project>.localhost` (labels in lower case, letters, digits and
  dashes), or the one set in `names`.
- **A built-in proxy** on 127.0.0.1 (and ::1): port 80 when this computer lets Forge listen there, else 18080
  (`http://web.shop.localhost:18080`). The app gets `Host: localhost:<port>` (dev servers' host checks pass) and
  `X-Forwarded-Host`; WebSockets (hot reload) pass; a redirect to `localhost:<port>` comes back as the name.
- **HTTPS** (`https: true`, the default): a second listener (rustls, the copy ureq already links) on 127.0.0.1 port
  443, else 18443 (`https://web.shop.localhost:18443`), proxying exactly like the HTTP one (`X-Forwarded-Proto:
  https`). Each name gets its own certificate on first use (SNI, 397 days, kept in memory), signed by:
- **A local certificate authority** made once per Forge data folder (`rcgen`, ECDSA P-256):
  `<data>/local-ca/forge-local-ca.crt` (public) and `forge-local-ca.key` (the private key, sealed with the vault key,
  owner-only 0600). Its name constraints let it vouch only for `localhost` and its subdomains, `.local` names, a
  custom suffix, and private, loopback and Tailscale addresses: a copied key can't impersonate a real website. A key
  that no longer opens (the vault key changed) is an error, never a silently new CA.
- **Trusting it is the person's step.** Settings > Local domains shows the file, its SHA-256 fingerprint and the
  command per OS: Windows `certutil -user -addstore Root <file>`, macOS `security add-trusted-cert -r trustRoot -k
  ~/Library/Keychains/login.keychain-db <file>`, Linux `update-ca-certificates` (or `trust anchor`) plus the NSS store
  (`certutil -d sql:<home>/.pki/nssdb`) for Chrome and Firefox. **Trust it** runs the per-user command on Windows and
  macOS only when clicked (the OS asks to confirm); in WSL it runs Windows' `certutil.exe` on the file's
  `\\wsl.localhost` path, because the browser is on Windows. Linux needs root: the commands are shown, then **I
  trusted it**. Addresses turn `https://` only once the person says the CA is trusted; until then both listeners
  serve every name and addresses stay `http://`.
- **Everywhere a URL shows** (the project page, Open buttons, MCP `list_projects`): the name instead of
  `localhost:<port>` while the proxy serves it.
- **Settings > Local domains**: every name and Open; HTTPS: the listener, the CA, Trust it / I trusted it, the
  commands per OS.
- **HTTP**: `GET /api/local-domains` (`{listening, httpsListening, httpsProblem, suffix, https, secure, trusted, ca:
  {path, windowsPath, fingerprint, instructions, canTrust, trustsIn}, names: [{project, service, host, url, httpsUrl,
  port}]}`); `POST /api/local-domains/trust` (the person at this computer only: runs the trust command);
  `POST /api/local-domains/trusted {trusted}` (the person: says the CA is, or is no longer, trusted).

## Config (`packages/local-domains.md`, per project `.forge/local-domains.md`)

| key | type | default | about |
| --- | --- | --- | --- |
| `status` | not-set-up \| setting-up \| ready \| needs-attention | | Forge's: set by install and checks |
| `suffix` | text | `localhost` | the name every project's names end with (browsers send *.localhost to this computer by themselves) |
| `port` | whole number | `80` | where the proxy listens (80: names without a port); when it can't, 18080 |
| `https` | true / false | `true` | HTTPS too, with certificates from the local certificate authority (trusting it is the person's step) |
| `https_port` | whole number | `443` | where the HTTPS listener listens (443: names without a port); when it can't, 18443 |
| `names` | map | `{}` | `project/service` -> name (a project's own file: `service` -> name), when <service>.<project>.<suffix> is not wanted |

Never a secret value: only vault names, in `secrets`.

## Setup

None: ready on install (the proxy starts at once). For `https://` addresses the person trusts the CA once (Settings >
Local domains); an agent never runs the trust command and can't mark it trusted.
