//! # `TableCellProxy`
//!
//! A handle for a remote object implementing the `org.a11y.atspi.TableCell`
//! interface.
//!
//! The `TableCell` interface provides methods to interact with individual cells inside
//! a table-like element. This includes retrieving its table-relative position ([`position`]),
//! row and column spans ([`row_span`], [`column_span`]), and associated header cells
//! (via [`get_row_header_cells`] or [`get_column_header_cells`]).
//!
//! ## D-Bus Addressing
//!
//! Since this interface is implemented dynamically on individual nodes within an
//! application's UI-tree, its D-Bus addressing (the unique bus name and object path)
//! varies per node. There is no static, well-known service destination or object path
//! applicable; address details must be resolved dynamically at runtime.
//!
//! ## How to obtain a `TableCellProxy`
//!
//! There are two idiomatic ways to obtain a `TableCellProxy`:
//!
//! ### 1. Safe conversion via [`ProxyExt`][pe] (Recommended)
//! If you already have an [`AccessibleProxy`][ap] representing a cell, you can safely
//! query and convert it using the [`ProxyExt`][pe] trait:
//!
//! ```rust,no_run
//! # use futures_lite::future::block_on;
//! use atspi_connection::AccessibilityConnection;
//! use atspi_proxies::proxy_ext::ProxyExt;
//! use atspi_proxies::accessible::ObjectRefExt;
//! use atspi_common::ObjectRefOwned;
//!
//! # block_on( async {
//! let a11y = AccessibilityConnection::new().await?;
//! let conn = a11y.connection();
//!
//! // Establish an `AccessibleProxy` for the cell node
//! let obj_ref = ObjectRefOwned::from_static_str_unchecked(":1.1000", "/org/a11y/atspi/accessible/root");
//! let accessible_node = obj_ref.into_accessible_proxy(&conn).await?;
//!
//! let proxies = accessible_node.proxies().await?;
//! let table_cell = proxies.table_cell().await?;
//! # Ok::<(), atspi_common::AtspiError>(())
//! # });
//! ```
//!
//! All proxies obtained through [`ProxyExt`][pe] share their underlying
//! [`zbus::Connection`], inheriting any P2P configuration if applicable.
//!
//! ### 2. Manual construction using the `builder`
//! If you know the exact D-Bus service destination and object path, you can
//! construct the proxy manually:
//!
//! ```rust,no_run
//! # use futures_lite::future::block_on;
//! use atspi_connection::AccessibilityConnection;
//! use atspi_proxies::table_cell::TableCellProxy;
//! use zbus::proxy::CacheProperties;
//!
//! # block_on( async {
//! let a11y = AccessibilityConnection::new().await?;
//! let conn = a11y.connection();
//!
//! let bus_name = ":1.1001";
//! let object_path = "/org/a11y/atspi/accessible/root";
//!
//! let table_cell = TableCellProxy::builder(&conn)
//!     .destination(bus_name)?
//!     .path(object_path)?
//!     .cache_properties(CacheProperties::No) // Disable property caching
//!     .build()
//!     .await?;
//! # Ok::<(), atspi_common::AtspiError>(())
//! # });
//! ```
//!
//! [`position`]: TableCellProxy#method.position
//! [`row_span`]: TableCellProxy#method.row_span
//! [`column_span`]: TableCellProxy#method.column_span
//! [`get_row_header_cells`]: TableCellProxy#method.get_row_header_cells
//! [`get_column_header_cells`]: TableCellProxy#method.get_column_header_cells
//! [pe]: crate::proxy_ext::ProxyExt
//! [ap]: crate::accessible::AccessibleProxy

use atspi_common::object_ref::ObjectRefOwned;

// The proxy macro attribute `assume_defaults = false` to avoid generating defaults service and path
// The generated defaults don't make sense in AT-SPI2 / accessibility-bus context
// see:
// <https://docs.rs/crate/zbus_macros/5.11.0/source/src/proxy.rs#191-193>
/// A handle for a remote object implementing the `org.a11y.atspi.TableCell` interface.
///
/// Implemented by the cells of a table. It provides the position, spans and headers of the cell.
#[zbus::proxy(interface = "org.a11y.atspi.TableCell", assume_defaults = false)]
pub trait TableCell {
	/// `GetColumnHeaderCells` method
	fn get_column_header_cells(&self) -> zbus::Result<Vec<ObjectRefOwned>>;

	/// `GetRowColumnSpan` method
	fn get_row_column_span(&self) -> zbus::Result<(bool, i32, i32, i32, i32)>;

	/// `GetRowHeaderCells` method
	fn get_row_header_cells(&self) -> zbus::Result<Vec<ObjectRefOwned>>;

	/// `ColumnSpan` property
	#[zbus(property)]
	fn column_span(&self) -> zbus::Result<i32>;

	/// `Position` property
	#[zbus(property)]
	fn position(&self) -> zbus::Result<(i32, i32)>;

	/// `RowSpan` property
	#[zbus(property)]
	fn row_span(&self) -> zbus::Result<i32>;

	/// `Table` property
	#[zbus(property)]
	fn table(&self) -> zbus::Result<ObjectRefOwned>;
}
