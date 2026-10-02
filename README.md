<!-- fleet:header:begin (rendered by `busbar-release plugin sync` from example-private/busbar-release template/ and busbar's plugins.yaml; edit it there) -->
# busbar-plane-streaming

First-party signed kind:plane plugin cdylib: the streaming plane, packaged as a droppable busbar plugin. Drop the signed tarball into plugins/.

| kind | alias | crate | busbar | license |
|---|---|---|---|---|
| `plane` | `streaming` | `busbar-plane-streaming-plugin` | 1.6.0 (pinned in `.busbar-ref`) | Apache-2.0 |

[![ci](https://github.com/GetBusbar/busbar-plane-streaming/actions/workflows/ci.yml/badge.svg?branch=dev)](https://github.com/GetBusbar/busbar-plane-streaming/actions/workflows/ci.yml)
<!-- fleet:header:end -->

## What it is for

`busbar-plane-streaming` is a `kind: plane` busbar plugin.

## Config

Configured under the `streaming` module name.

## Build

```bash
cargo build --release -p busbar-plane-streaming-plugin
```

## Tests

```bash
cargo test --workspace --locked
```

## License

Apache-2.0. See [LICENSE](LICENSE).
