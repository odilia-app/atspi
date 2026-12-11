use atspi::{
	connection::{AccessibilityConnection, Peer, P2P},
	proxy::accessible::ObjectRefExt,
	zbus::names::OwnedBusName,
	Interface,
};
use std::{
	sync::{Arc, Mutex},
	time::Duration,
};
use tracing::{info, warn};
use tracing_subscriber::fmt;

const CHILD_NAME: &str = "gedit";
const VERBOSITY: bool = false;
const SLEEP_DURATION: Duration = Duration::from_millis(250); // 0.25s

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
	// Configure a custom tracing event formatter
	let format = fmt::format()
		.with_level(true) // level: severity level (error, warn, info)
		.with_target(false) // target: originating process::path
		.with_thread_ids(true)
		.with_thread_names(true)
		.compact();

	// Create a `fmt` subscriber that uses our custom event format, and set it as the default.
	tracing_subscriber::fmt().event_format(format).init();

	info!("CI(p2p): Set session accessibility to true");
	atspi::connection::set_session_accessibility(true)
		.await
		.expect("Failed to set session accessibility");

	info!("CI(p2p): Create accessibility connection");
	let a11y = AccessibilityConnection::new()
		.await
		.expect("Failed to create accessibility connection");

	let peers = a11y.peers();

	info!("CI(p2p): Launching child process \"{CHILD_NAME}\"");
	let mut child_process = launch_child(CHILD_NAME, None, VERBOSITY);

	let registered = verify_peer_connection(&a11y).await;
	tokio::time::sleep(SLEEP_DURATION).await;
	info!("CI(p2p): Terminating \"{CHILD_NAME}\"");

	// Termination and removal of child
	child_process.kill().expect("Failed to kill child process");
	child_process.wait().expect("Failed to wait on process");

	let bus_name = registered?;
	let mut mapping = Vec::new();

	// Poll the registry repeatedly to give the app time to be removed (up to 10 seconds)
	info!("CI(p2p): Waiting for \"{CHILD_NAME}\" to de-register...");
	for _ in 0..40 {
		tokio::time::sleep(SLEEP_DURATION).await;
		mapping = bus_names_to_human_readable(&a11y).await;
		if a11y.get_peer(&bus_name).is_none() && !mapping.iter().any(|(name, _)| *name == bus_name)
		{
			break;
		}
	}

	print_peers(peers, &mapping).await;

	assert!(a11y.get_peer(&bus_name).is_none(), "gedit is still in the peer list");
	assert!(!mapping.iter().any(|(name, _)| *name == bus_name), "gedit is still in the registry");

	info!("CI(p2p): ✅ Peer removal assertion passed");
	info!("CI(p2p): ✅ All assertions passed, exiting");
	Ok(())
}

async fn verify_peer_connection(
	a11y: &AccessibilityConnection,
) -> Result<OwnedBusName, Box<dyn std::error::Error + Send + Sync>> {
	info!("CI(p2p): Waiting for \"{CHILD_NAME}\" to register...");
	for _ in 0..40 {
		tokio::time::sleep(SLEEP_DURATION).await;
		let mapping = bus_names_to_human_readable(a11y).await;
		for (bus_name, name) in &mapping {
			if !name.to_lowercase().contains(CHILD_NAME) {
				continue;
			}
			let Some(peer) = a11y.get_peer(bus_name) else { continue };
			print_peers(a11y.peers(), &mapping).await;
			let root = peer.as_root_accessible_proxy().await?;
			if root.name().await? != *name {
				return Err("the peer and registry identify different apps".into());
			}
			verify_peer_lookup(a11y, &peer, bus_name, name).await?;
			info!("CI(p2p): Peer insertion and root name verified");
			return Ok(bus_name.clone());
		}
	}
	Err("gedit did not register as an AT-SPI peer".into())
}

// Look up an already-running app independently through its bus name and the registry.
async fn verify_peer_lookup(
	a11y: &AccessibilityConnection,
	peer: &Peer,
	bus_name: &OwnedBusName,
	name: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
	let discovered = Peer::try_from_bus_name(bus_name.as_ref().clone(), a11y.connection()).await?;
	if discovered.unique_name() != peer.unique_name() {
		return Err("discovery and the peer listener returned different peers".into());
	}
	let object = a11y
		.find_by_name(name)
		.await?
		.into_iter()
		.find(|obj| obj.name_as_str() == Some(bus_name.as_str()))
		.ok_or("the registry lookup did not return the peer's root")?;
	let interfaces = discovered.proxies(object.path()).await?.interfaces();
	if !interfaces.contains(Interface::Application) {
		return Err("the peer root does not expose the Application interface".into());
	}

	let direct = discovered.as_accessible_proxy(&object).await?;
	let bus = object.into_accessible_proxy(a11y.connection()).await?;
	if direct.inner().connection().is_bus() || !bus.inner().connection().is_bus() {
		return Err("expected one peer connection and one accessibility bus connection".into());
	}
	if direct.get_role().await? != bus.get_role().await? {
		return Err("the peer and the accessibility bus reported different root roles".into());
	}
	Ok(())
}

async fn print_peers(peers: Arc<Mutex<Vec<Peer>>>, mapping: &[(OwnedBusName, String)]) {
	info!("CI(p2p): Printing peers...");

	let peers_locked = match peers.lock() {
		Ok(peers_locked) => peers_locked,
		Err(e) => {
			warn!("Failed to lock peers: {}", e);
			return;
		}
	};
	let total_peers = peers_locked.len();

	// The take iterator adaptor will take max. N elements from left to right, so we reverse the iterator first
	let last_peers: Vec<&Peer> = peers_locked.iter().rev().take(3).collect();

	// If there are more than 3 peers, indicate there are more
	if total_peers > 3 {
		println!("Peer: ... (total: {total_peers})");
	}

	// Print in reverse to restore chronological order
	for peer in last_peers.iter().rev() {
		let unique_name = peer.unique_name();

		// Look up the human-readable name from the mapping
		// Mapping may be longer than `last_peers`
		let human_readable = mapping
			.iter()
			.find_map(|(bus_name, name)| {
				if bus_name.as_str() == unique_name.as_str() {
					Some(name.clone())
				} else {
					None
				}
			})
			.unwrap_or_else(|| "not found".to_string());

		println!("Peer: \"{unique_name}\", human readable name: \"{human_readable}\"");
	}

	if total_peers == 0 {
		info!("CI(p2p): No peers found");
	} else {
		println!();
	}
}

// Gets the accessible apps in registry, returns a mapping of bus names to human readable names
async fn bus_names_to_human_readable(
	a11y: &AccessibilityConnection,
) -> Vec<(OwnedBusName, String)> {
	let conn = a11y.connection();

	let registry_accessible = a11y
		.root_accessible_on_registry()
		.await
		.expect("Failed to get root accessible on registry");

	let children = registry_accessible
		.get_children()
		.await
		.expect("Failed to get children of root accessible");

	// Create a mapping of bus_names to human readable names
	let mut bus_name_to_human_readable: Vec<(OwnedBusName, String)> =
		Vec::with_capacity(children.len());

	for child in children {
		let ap = child
			.as_accessible_proxy(conn)
			.await
			.expect("Failed to get accessible proxy");

		let natural_name = ap.name().await.expect("Failed to get name");
		let bus_name: OwnedBusName = ap.inner().destination().to_owned().into();
		bus_name_to_human_readable.push((bus_name, natural_name));
	}

	bus_name_to_human_readable
}

fn launch_child(child_name: &str, child_arg: Option<&str>, verbose: bool) -> std::process::Child {
	let mut command = std::process::Command::new(child_name);
	if let Some(arg) = child_arg {
		command.arg(arg);
	}

	// With inherit() - child output mixes with parent output
	// With null() - only parent output appears, child is silenced.
	if verbose {
		command
			.stdout(std::process::Stdio::inherit())
			.stderr(std::process::Stdio::inherit());
	} else {
		command
			.stdout(std::process::Stdio::null())
			.stderr(std::process::Stdio::null());
	}

	command.spawn().expect("Failed to launch child process")
}
