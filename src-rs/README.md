# api-gateway in Rust

A port of the gateway in [`../src`](../src) that reads the same route file, environment variables and headers.
It is not published yet: the .NET image is still the one to run.

## Build and test

```sh
./parity.sh                                  # lint, test, compare with the .NET gateway built from this checkout
PARITY_ROUTES=/path/routes.json ./parity.sh  # also call every route of your own table through both
docker build -t api-gateway-rs .
```

`tests/parity.rs` talks to a gateway over HTTP with the upstream inside the test process.
`GATEWAY_IMAGE` names the reference image; `GATEWAY_BIN` replaces the binary under test.

## Where it differs from the .NET gateway, on purpose

| Case | .NET | Rust |
|---|---|---|
| A downstream sends `Set-Cookie` | Not relayed; kept in the HTTP client's cookie store | Not relayed; not stored |
| `%3F` or `%23` in a path | Drops everything after it, including the query | Keeps it in the path |
| `..` in a path, encoded or not | Resolved by the server | Resolved before matching, to the same effect |
| A repeated identity header | Joined with commas | 400 |
| Request bodies | Buffered | Streamed, so a 307 or 308 reply to a request with a body is relayed, not followed |
| Merged OpenAPI document | Lists the catch-all `/{slug}` route and its schema; `outputVersion` 3.0, 3.1 or 3.2 | Neither listed; 3.1 only; cached 60 s |

## Not there yet

- OTLP is gRPC only; `OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf` is not supported.
- The port comes from `ASPNETCORE_HTTP_PORTS` only, not `ASPNETCORE_URLS`, and there is no HTTPS listener.
- `Logging:LogLevel:Default` is read; per-category levels are not.
- WebSocket pass-through has one end-to-end test; the .NET suite's limit, drain and back-pressure cases are not ported.
- A comparison covers status, headers, body and what the upstream received, not timing or behaviour under failure part-way through a body.
