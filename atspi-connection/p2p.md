# P2P introduction

Peer-to-Peer (P2P) support in [atspi](../atspi) enables direct connections to applications, bypassing the central accessibility bus when possible. This can significantly reduce method-call latency and improve performance, especially on systems with many accessible applications that support it.

We aim to integrate peer-to-peer communication in `atspi`'s API with the least friction for users, all behind a "p2p" feature.

The `Application` interface offers `GetApplicationBusAddress` which returns a bus address for direct communication.

## `AccessibilityConnection`

`AccessibilityConnection` discovers an application's direct P2P address lazily on its first P2P-aware lookup, rather than probing every application during connection construction. Ready direct connections are reused by unique bus name, concurrent lookups for the same owner share one discovery attempt, and normal P2P unavailability transparently falls back to the shared accessibility bus.

In practice, if you want to perform a method call on an `ObjectRef`, just get the `AccessibleProxy` for that object with `object_as_accessible`:

```rust
let obj_ap = a11y.object_as_accessible(obj).await?;
let name = obj_ap.name().await?;
```

## feature "p2p"

For `atspi` users who do not perform method calls or query properties, P2P is gated behind the "p2p" feature. Those users will need to opt out of default features.

The feature "p2p" is enabled by default. Initialization does not enumerate applications or open direct connections; it only subscribes to D-Bus `NameOwnerChanged` signals so cached peer state is invalidated when an application disconnects from the bus. Ownership signals never trigger remote calls or peer discovery.

If users opt out, no peer discovery state is kept and atspi will not listen for ownership updates.

## traits `P2P` and `Peer`

Discovered peers are cached by `AccessibilityConnection` per unique bus owner. Capability probing and direct connection setup share a bounded discovery deadline (1 second); unsupported applications remain cached until they disconnect, while transient failures use bounded per-owner backoff before retrying.

The `Peer` struct can be considered a handle to individual peers that do support P2P and allows:

- getting an `AccessibleProxy` for a given path
- getting an `AccessibleProxy` for the root object
- getting a `ProxyExt::Proxies` object to conveniently get any proxy that object supports

The `P2P` trait offers the higher level API and is implemented for `AccessibilityConnection` and allows:

- getting or lazily discovering a peer by bus name (`get_peer(&name).await?`)
- taking a detached `Vec<Peer>` snapshot of currently ready peers (`peers()`)
- getting an `AccessibleProxy` for the root object by bus name - may or may not support P2P
- getting an `AccessibleProxy` for any `ObjectRef` - may or may not support P2P

### Migrating from eager peer storage

- `P2P::get_peer` is now async and returns `AtspiResult<Option<Peer>>` (`connection.get_peer(&name).await?`).
- `P2P::peers` now returns an owned `Vec<Peer>` snapshot instead of `Arc<Mutex<Vec<Peer>>>`.

## `p2p_tree` example

You are invited to try and run the following. This assumes your PWD is the repository.

```shell
cargo run --release --example p2p_tree
```

The example walks all nodes in the accessibility tree and queries each node for its role.
The example registers the time it took to construct the tree.

The `p2p_tree` example constructs the tree using three methods:

1. **Bus:** Queries all nodes of all applications over the accessibility bus (baseline).
2. **P2P Sequential:** Queries each application's nodes over a P2P connection (if available), one after another.
3. **P2P Parallel:** Distributes queries to all applications (over P2P connections if available), parallel in the sense that queried applications get to work in parallel.

```shell
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/examples/p2p_tree`
Here's that data presented as a nicely aligned Markdown table:

| D-Bus operation                | Node count | Time (ms) |
| :----------------------------- | :--------- | :-------- |
| Building tree (bus)            | 10445      | 2144.92   |
| Building tree (P2P)            | 10446      | 1077.20   |
| Building tree (P2P "parallel") | 10446      | 847.70    |
| ---                            | ---        | ---       |
| Speedup (p2p vs bus)           | 1.99x      |           |
| Speedup (p2p-par vs bus)       | 2.53x      |           |

```

The results depend on the ratio of applications that do and do not support P2P on the bus.
Performance also depends on your hardware.
The above ran on an Intel Core Ultra 155H.
