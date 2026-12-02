# x-update transfer: how an update's parts reach the server

Status: declared, not served. It extends the [x-update](x-update.md) contract so that a server
and a client can state what they expect of each other; nothing in it changes what a server serves
today, and whether a given server implements pulling is that server's decision.

## Problem

Today every part of an update is pushed: the client uploads the manifest and each payload to the
update's bulk-data collection, then sends `prepare`. Some executors can fetch a payload
themselves, from the URI the manifest names (a content store, a time-limited download URL), and
some deployments want them to: the bytes then travel once, straight to the device, instead of
through the client. An embedding machine manager may already do this outside the `/updates`
lifecycle (`x-ota-pull-update`, a whole-campaign operation). A client of `/updates` cannot tell
which parts the server wants pushed and which it will fetch, so it pushes everything.

Pulling is also the usual shape of an over-the-air update: the campaign reaches the vehicle as a
small manifest, pushed over whatever channel is at hand (a message bus, a diagnostic session), and
the vehicle then fetches the payloads itself. The vehicle's connection comes and goes, so the
fetch has to continue where it stopped instead of starting again. A push through a client cannot
do that for the vehicle; a pull by the server can.

## What ISO 17978-3 says

- §7.18.9 (register, `POST /updates`): the request body and its `Content-Type` are "ExVe
  manufacturer and SOVD server implementation specific"; only the `201`, `Location` and `id` are
  fixed. How the update's bytes reach the server is left to the implementation.
- §7.18.1.3, step 2 (prepare): the update "is prepared for installation, by downloading it from the
  OTA backend, validating its applicability …". The standard's own picture is the server pulling at
  prepare.
- §7.18.3 Table 261 (update details) has no transfer attribute; `origin` (`remote`, `proximity`)
  says who triggers the update, not how its bytes move.
- §7.20 (bulk-data upload) is the standard push form, which x-update already uses on an update's
  bulk-data collection.
- §5.4.5: anything custom is an `x-<ext>-<name>` extension.

So stating the transfer is an x-update extension, beside the standard members, and pulling at
`prepare` is the behaviour §7.18.1.3 describes.

## The contract

An entity states which transfer modes it supports. The client reads that and offers an update
that suits: for an entity that pulls, a manifest whose parts carry URIs the entity can fetch
from; otherwise it pushes the parts. Fetching is the entity's job from there on. The client may
always push: a part uploaded before `prepare` is used as uploaded and is not fetched.

Nothing is negotiated per part. The server does not read the manifest (it is the executor's), so
it does not say part by part what it will do; the listing's `present` flag already tells a client
which parts the executor holds.

### Capability: what an entity can do

`GET {entity}` (component body), beside the existing members:

```json
"capabilities": { "x-update": { "verdict": true, "verdict_scope": "node", "transfer": ["pull", "push"] } }
```

`transfer` lists the modes the entity's executor supports, preferred first. Absent means
`["push"]`, which is every server before this member. The node-level capability document carries
the same list per update target, so one read covers the node:

```json
"x-update": { "update-targets": ["host", "vm1", "vm2", "apps"], "transfer": { "host": ["push"], "vm1": ["push"], "vm2": ["pull", "push"], "apps": ["push"] } }
```

Both members are served under `/v1` only.

### The client's side

- `push` only: upload the manifest and every part the executor does not hold, then `prepare`, as
  today.
- `pull` listed: upload the manifest alone and send `prepare`. The entity fetches what it lacks.
  If a fetch fails the update goes FAILED; the client may `DELETE` it and register again, pushing
  the parts this time.
- A client that knows a part's URI is not reachable from the entity pushes that part.

### Pulling

- **The manifest is verified first.** A server dereferences no URI from a manifest it has not
  authenticated. Whatever the executor checks before it would install from a manifest (its
  signature against the trust it holds, that it applies to this entity, that it is not a
  rollback) is checked before the first fetch; a manifest that fails the check fails the update
  without a single request leaving the server.
- The source is the part's URI in the verified manifest, and only that: a client cannot name
  another source for a part. A deployment may narrow what the server fetches from (schemes,
  hosts); a part whose URI is outside that is not fetched and has to be pushed.
- What is fetched is untrusted until it matches. The executor checks a fetched part against the
  digest and size the manifest commits to, as it checks an uploaded one, and reads no more than
  the committed size; a mismatch fails the update (FAILED, standard error object).
- The fetch happens in `prepare`: PREPARING covers it, and the standard `progress` counts it.
- **A lost connection is not a failure.** The executor keeps what it has fetched and continues
  from there when the source is reachable again (for HTTP, a range request); it does not start
  the part again, and the update stays PREPARING meanwhile. `prepare` fails for a part only when
  the source refuses it or does not have it, when the fetched part does not match the manifest,
  or when the client ends the update (`DELETE`). The update then goes FAILED and the client may
  register again, pushing the part this time.
- The URI must be reachable from the server, and valid until `prepare` has fetched it (a
  time-limited URL is issued for the server's network, not the client's). A client that knows it
  is not reachable pushes the part: an upload is always accepted while the update is REGISTERED.
- Credentials: none beyond the URI. The server presents nothing of its own to the source (no
  device certificate, no token it holds for other purposes) unless the deployment configures
  it. A URI that needs a bearer the server does not have is the client's to push.

### Backward compatibility

A server that serves no `transfer` is a server that takes pushes only. A client that ignores
`transfer` pushes everything, which a server serving this accepts unchanged.

### In this crate

- A `DiagnosticBackend` method reporting the entity's supported modes (default `["push"]`); the
  two capability documents are built from it.
- The fetch itself is the backend's, as an embedding machine manager's copy-versus-fetch
  reconciliation of the parts it lacks already is; this crate only reports the capability.

## Open questions

1. When the fetch happens. §7.18.1.3 places the download in `prepare`, and this document follows
   it. An executor that fetches later (while installing) reports the fetch in a different phase
   than a client would expect; it should move to `prepare` before it lists `pull`.
2. Resolving a content-addressed URI. A manifest may name a part by its digest alone
   (`sha256:<hex>`) and leave the source to the deployment. Where the entity gets that source
   from (its configuration, the campaign) is not stated here yet.
3. Naming. §5.4.5 reads `x-<ext>-<name>`, with `<ext>` leading back to the extension's source;
   `x-update` and its verbs have no `<ext>` part. This document keeps the new member inside the
   existing `x-update` object, consistent with what is served. Should the x-update names move to
   an `x-<ext>-` form as a whole, separately?
4. Should the server be able to require `pull` (refuse an upload with 409), e.g. to keep large
   payloads off the client link? This document never refuses an upload.
5. `x-ota-pull-update` (the whole-campaign pull operation of an embedding machine manager) is that
   embedder's own extension and outside this contract. Once a server serves pull on `/updates`,
   one of the two is redundant for it; which one stays is the embedder's decision.
