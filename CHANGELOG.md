# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- A Rust port of the gateway, published as `bklooste/api-gateway-rs` (amd64 and arm64). See `src-rs/README.md`.
- Optional per-route `WebSocket` (`IdleTimeoutSeconds`, `MaxLifetimeSeconds`): a WebSocket handshake is passed through
  to the backend once the route's scope predicates pass, and bytes are then relayed both ways unread. A route without
  it still forwards a handshake as a plain GET, so no existing route changes. Load-time rules: an object, no
  `Cache`/`Translate`/`Async`/`ResponsePath`, no `Method` other than GET; a route with no scope predicate logs a
  warning. New settings under `gateway:webSocket`: `maxConnections` (default 1000 per instance, 503 above it),
  `handshakeTimeoutSeconds` (30) and `drainSeconds` (10). New metrics: `gateway.websocket.active` and
  `gateway.websocket.duration`.

### Fixed

- A backend that serves its OpenAPI document at `/openapi/v1.json` only (the ASP.NET Core default) is now in the merged
  document: that path is read when `/swagger/v1/swagger.json` answers 404.
- Rust port: a backend's OpenAPI document that cannot be read is logged with its status code, as a warning, and once
  until the outcome changes. It was an error without the status on every rebuild of the merged document.
- The gateway no longer keeps a cookie store for downstream calls. A `Set-Cookie` from a downstream is not sent back
  on later requests; the caller's own `Cookie` header is forwarded as before.
- A compressed downstream response keeps its `Content-Encoding` (and adds `Vary: Accept-Encoding`). The caller's
  `Accept-Encoding` was already forwarded, so the backend compressed, and the gateway relayed the bytes without
  saying so: clients could not read the body. Error bodies and `ResponsePath` routes, which the gateway reads
  itself, are now decompressed first.

- A `+` in a query value is a space, as in any form-encoded query. It used to reach the backend as a literal plus
  (`Tide+notes` sent on as `Tide%2Bnotes`), while the `{query:name}` scope check, which reads ASP.NET's
  `Request.Query`, saw a space, so the value checked and the value forwarded differed. Keys and values are now form
  decoded and sent on as `%20`. A client that sent `+` meaning a literal plus must send `%2B` (#19).

### Documented

- The README now states that a comma splits a query value into repeated parameters and that a synchronous route
  answers 200 for any 2xx (#19).

- Route selection checks specificity before method. A shorter route that names the request's `Method` no longer
  takes a request from a more specific route with no `Method`: before, `GET v1/admin/brand/acme/icon/logo.svg` went
  to a `GET v1/admin/brand/{brand}` route, rewritten to the wrong upstream, instead of to the method-agnostic
  `v1/admin/brand/{brand}/icon/{name}` route. `Method` now only breaks ties between equally specific routes; a
  request no matching route accepts is still rejected with 400. Check a route table for requests that relied on
  the old order: a shorter route naming a method that a deeper method-agnostic route shadows now loses them.

- A write whose body is over 30 KB no longer fails with a 500 when the root filesystem is read-only (as
  Kubernetes runs the gateway with `readOnlyRootFilesystem`). The body was spilled to a temp file by
  request buffering; it is now read once into memory, and copied once instead of twice.

### Changed

- Downstream error bodies no longer reach the caller as-is. A 4xx ProblemDetails carrying a `code`
  extension (an error key) passes through; every 5xx, and any 4xx without a key, is logged with its
  original body and replaced with `{"status":…,"title":…,"code":"Http<status>"|"Http5xx","traceId":…}`.
  An unreachable downstream returns the same shape as a 502 instead of an unhandled 500.

### Added

- Optional per-route `Async` (`MaxWaitSeconds`, `TimeoutSeconds`, `ResultTtlSeconds`): the call is handed to the
  `scheduler` endpoint (async-scheduler 0.3+) under a fresh handle owned by the caller's `userId`. With
  `Prefer: wait=N` the client gets the downstream's answer within that time, through the usual error mapping;
  otherwise a `202` with `Retry-After` and `{"handle","state"}`, and it polls an ordinary route to the scheduler's
  `v1/jobs/{handle}/result`. Load-time rules: a scope predicate, no `Cache`/`Translate`/`ResponsePath`, an
  `EndPoints:scheduler`, and limits (`gateway:async:maxTimeoutSeconds`, default 30). Routes without it are unchanged.
- `Retry-After` from a downstream is passed to the client.
- Optional per-route `"Translate": true`: the response is routed through the `translate` endpoint
  (`translate/<path>?<query>&translateUpstream=<upstream>`), target language from `?lang=`. With `Cache` as
  well, the cache sits in front of the translate service and `lang` is added to the cache key. Routes
  without it, and deployments without a `translate` endpoint, are unchanged.
- `GLOBAL_`-prefixed env vars: environment-wide defaults from a shared env file, read at the lowest
  precedence (below `appsettings.json`). `DOTNET_` vars still override everything.
- Reads downstream OpenAPI 3.0, 3.1 and 3.2 documents (Microsoft.OpenApi 3.x). Before, a 3.2 document
  failed to load and that service's paths were missing from the merged document.
- `gateway:openApi:outputVersion` (`3.0` | `3.1` | `3.2`, default `3.1`): the version the merged document is
  emitted as. An unknown value fails startup.
- `{brand}` in `ProxyUrl`, filled from the brand header like `{userId}`.
- `{path:name}` scope placeholder: the request's value for the `{name}` segment of `ApiUrl`.
- `gateway:overwriteBrandQueryParam` (default `true`): turn off on an admin deployment so the caller's
  `?brand=` reaches the backend instead of being replaced with the admin's own brand.
- `gateway:endpointRefreshMinutes` (default `5`, `0` disables the timer) and
  `gateway:endpointResolveTimeoutSeconds` (default `2`): a background runner re-reads `EndPoints` on every
  config change and on that interval, and publishes the result as a new immutable snapshot without blocking
  requests. A name new to the map goes live at once; a changed URL is adopted only once its host resolves,
  one entry at a time, otherwise the last-known-good URL is kept. A route file that fails to parse, or an
  `EndPoints` section that has gone empty, leaves the map as it was.

### Changed

- **Breaking:** requires .NET 11 (`net11.0`, SDK pinned in `global.json`); the image is built on
  `aspnet:11.0-resolute-chiseled`.
- **Breaking:** the merged OpenAPI document is emitted as 3.1 by default instead of 3.0. Set
  `gateway:openApi:outputVersion: "3.0"` to keep the old output.
- **Breaking:** the gateway no longer sets a `customerId` query parameter (it only sets `userId` and `brand`),
  and a caller-sent `customerId` now passes through as an ordinary parameter. Backends must use `userId` for
  the caller's identity.
- **Breaking:** `customerid` is no longer in the default `gateway:headers:forwardedIdentityHeaders`. The
  authenticating proxy is expected neither to produce nor to pass it on.

### Fixed

- Downloads lost their `Content-Disposition` header, so files arrived without their name.
- `EndPoints` was read once at startup, so a route file edit that renamed a backend reloaded the routes
  but not the endpoint they named: every request on that route failed with "BaseAddress must be set" until
  the gateway was restarted. Endpoints now follow the route file like the route table does.

- Initial release. Config-driven routing, per-route scope authorization, URL rewriting, response
  projection, opt-in caching via http-rediscache, downstream OpenAPI merging and OTLP telemetry.
- Route table mounted separately from the image's own settings and watched for changes, so routing
  can be updated without a restart. A malformed file is rejected and the last good table keeps
  serving.
