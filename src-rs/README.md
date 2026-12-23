# api-gateway in Rust

A port of the gateway in [`../src`](../src) that reads the same route file, environment variables and headers.
It is published as [`bklooste/api-gateway-rs`](https://hub.docker.com/r/bklooste/api-gateway-rs), with the same version
number as the .NET image built from the same commit. It has not yet carried real traffic: see the differences below
before swapping it in.

## Build and test

```sh
./parity.sh                                  # lint, test, compare with the .NET gateway built from this checkout
PARITY_ROUTES=/path/routes.json ./parity.sh  # also call every route of your own table through both
docker build -t api-gateway-rs .
```

| Tests | Cover |
|---|---|
| `tests/routing.rs`, `authorization.rs`, `endpoints.rs` | Matching, rewriting, URLs, scopes, table checks and endpoint changes, on the library |
| `tests/websocket.rs` | Socket pass-through over HTTP, with a downstream that misbehaves on purpose |
| `tests/parity.rs` | The gateway over HTTP, and the comparison with the reference image |

`GATEWAY_IMAGE` names the reference image for the comparison, `GATEWAY_UNDER_TEST` runs the WebSocket tests
against an image, and `GATEWAY_BIN` replaces the binary under test in `parity.rs`.

## Where it differs from the .NET gateway, on purpose

| Case | .NET | Rust |
|---|---|---|
| `%3F` or `%23` in a path | Drops everything after it, including the query | Keeps it in the path |
| `..` in a path, encoded or not | Resolved by the server | Resolved before matching, to the same effect |
| A repeated identity header | Joined with commas | 400 |
| Request bodies | Buffered | Streamed, so a 307 or 308 reply to a request with a body is relayed, not followed |
| Merged OpenAPI document | Lists the catch-all `/{slug}` route and its schema; `outputVersion` 3.0, 3.1 or 3.2 | Neither listed; 3.1 only; cached 60 s |

## Not there yet

- OTLP is gRPC only; `OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf` is not supported.
- The port comes from `ASPNETCORE_HTTP_PORTS` only, not `ASPNETCORE_URLS`, and there is no HTTPS listener.
- `Logging:LogLevel:Default` is read; per-category levels are not.
- Not ported from the .NET suite: the log and metric contents of a socket, the warning for an open socket route,
  and the compose tests that use the real cache and scheduler images.
- A comparison covers status, headers, body and what the upstream received, not timing or behaviour under failure part-way through a body.
