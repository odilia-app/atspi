# Update Log

## Unreleased — migrating to zbus 6

The workspace now requires Rust 1.89 (previously 1.87). If your application
passes messages, proxies, object paths or variants across the AT-SPI API,
update its direct zbus dependency to 6.6 or enable the `zbus` feature on
`atspi` and import `atspi::zbus`.

### Public types and errors

| Previous API | Replacement |
| --- | --- |
| `zbus_names::UniqueName` | `zbus::names::UniqueName` |
| `zvariant::ObjectPath` | `zbus::ObjectPath` |
| `zvariant::Value` and `zvariant::OwnedValue` | `zbus::Variant` and `zbus::OwnedVariant` |
| `zvariant::serialized::Context::new_dbus(LE, 0)` | `zbus::wire::serialized::Context::new(LE, 0)` |
| `AtspiError::ZBusNames`, `AtspiError::Zvariant` and `AtspiError::Zbus(String)` | `AtspiError::Zbus(zbus::Error)` |

Update exhaustive matches on `AtspiError`. You can inspect the underlying
`zbus::Error` directly or call `to_string()` if you need a display string.

### Builders and runtimes

Message, proxy and connection builders defer errors until construction.
For example, change `builder.destination(name)?.path(path)?.build().await?`
to `builder.destination(name).path(path).build().await?`. Message builders
finish with `build(&body)?`.

With the `tokio` feature enabled, connections and peer discovery use the
current Tokio runtime when available. Otherwise they use zruntime.
If you configure zbus directly, replace its `async-io` feature with
`default-rt` and enable `proxy` for client proxies. The `atspi` crate
selects these features for its optional zbus re-export.

See the [upstream zbus migration guide](https://z-galaxy.github.io/zbus/upgrading-to-6.html)
for the full list of zbus changes.

## Earlier releases

* `0.10.0`
  * Add new traits matching the traits used to generate `zbus::Proxy{,Blocking}` structs.
  * Add new auto-implementations of the new traits for all `*Proxy` and `*ProxyBlocking` types.
  * Make the `Convertible` trait generic.
  * Make all `*Ext` traits generic.
    * NOTE: No implementations are provided for `AccessibleExtBlocking`.
    * Provide implementations of `*Ext` based on implementing (usually) `*` and `*ExtError` traits.
  * All of this means that the implementations are now generic over any type which implements the appropriate traits.
