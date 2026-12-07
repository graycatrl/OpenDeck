use std::sync::LazyLock;

use openaction::*;

#[cfg(target_os = "linux")]
use enigo::InputError;
use enigo::{
	Enigo, Settings,
	agent::{Agent, Token},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value::Null, json};
use tokio::sync::Mutex;

#[derive(Default)]
struct InputConnection {
	enigo: Option<Enigo>,
	#[cfg(target_os = "linux")]
	restoring_portal: bool,
}

static INPUT: LazyLock<Mutex<InputConnection>> =
	LazyLock::new(|| Mutex::new(InputConnection::default()));

async fn execute_input(value: Option<String>) -> Result<(), anyhow::Error> {
	let Some(value) = value else {
		return Ok(());
	};
	if value.trim().is_empty() {
		return Ok(());
	}

	let tokens: Vec<Token> = ron::from_str(&value)?;
	let mut guard = INPUT.lock().await;
	if guard.enigo.is_none() {
		#[cfg(target_os = "linux")]
		let settings = Settings {
			restore_token: crate::current_settings()
				.read()
				.unwrap()
				.enigo_restore_token
				.clone(),
			..Default::default()
		};
		#[cfg(not(target_os = "linux"))]
		let settings = Settings::default();

		// Keep the portal's cached D-Bus connection on the plugin's Tokio runtime.
		let enigo = tokio::task::spawn_blocking(move || Enigo::new(&settings)).await??;
		#[cfg(target_os = "linux")]
		if let Some(token) = enigo.restore_token() {
			guard.restoring_portal = false;
			let settings = {
				let mut settings = crate::current_settings().write().unwrap();
				settings.enigo_restore_token = Some(token);
				settings.clone()
			};
			// Send tokens in connection order before releasing the input guard.
			if let Err(error) = set_global_settings(settings).await {
				log::warn!("Failed to send input simulation restore token: {error}");
			}
		}
		guard.enigo = Some(enigo);
	}

	tokio::task::spawn_blocking(move || -> Result<(), anyhow::Error> {
		let connection = &mut *guard;
		let enigo = connection.enigo.as_mut().unwrap();
		for token in tokens {
			if let Err(error) = enigo.execute(&token) {
				#[cfg(target_os = "linux")]
				if is_libei_connection_error(&error) {
					connection.restoring_portal |= enigo.restore_token().is_some();
					// The sequence may have partially executed. Reconnect on the next action.
					connection.enigo.take();
				} else if should_retry_portal(connection.restoring_portal, &error) {
					// Keep a working fallback while it still has keys pressed.
					let (keys, keycodes) = enigo.held();
					if keys.is_empty() && keycodes.is_empty() {
						connection.enigo.take();
					}
				}
				return Err(error.into());
			}
		}
		Ok(())
	})
	.await?
}

// Enigo reports these libei transport failures through its generic Simulate variant.
#[cfg(target_os = "linux")]
fn is_libei_connection_error(error: &InputError) -> bool {
	matches!(
		error,
		InputError::Simulate(
			"Failed to flush libei context"
				| "Failed to update libei context"
				| "cannot simulate input: the EIS implementation disconnected the client"
		)
	)
}

#[cfg(target_os = "linux")]
fn should_retry_portal(restoring_portal: bool, error: &InputError) -> bool {
	restoring_portal
		&& matches!(
			error,
			InputError::Simulate("No protocol to simulate the input")
		)
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct InputSimulationSettings {
	down: Option<String>,
	up: Option<String>,
	anticlockwise: Option<String>,
	clockwise: Option<String>,
}

pub struct InputSimulationAction;
#[async_trait]
impl Action for InputSimulationAction {
	const UUID: &'static str = "com.amansprojects.starterpack.inputsimulation";
	type Settings = InputSimulationSettings;

	async fn key_down(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
	) -> OpenActionResult<()> {
		if let Err(error) = execute_input(settings.down.clone()).await {
			log::warn!("Failed to simulate input: {error}");
			instance
				.send_to_property_inspector(json!({ "error": error.to_string() }))
				.await?;
		} else if settings.down.as_ref().is_some_and(|x| !x.trim().is_empty()) {
			instance
				.send_to_property_inspector(json!({ "error": Null }))
				.await?;
		}
		Ok(())
	}

	async fn key_up(&self, instance: &Instance, settings: &Self::Settings) -> OpenActionResult<()> {
		if let Err(error) = execute_input(settings.up.clone()).await {
			log::warn!("Failed to simulate input: {error}");
			instance
				.send_to_property_inspector(json!({ "error": error.to_string() }))
				.await?;
		} else if settings.up.as_ref().is_some_and(|x| !x.trim().is_empty()) {
			instance
				.send_to_property_inspector(json!({ "error": Null }))
				.await?;
		}
		Ok(())
	}

	async fn dial_down(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
	) -> OpenActionResult<()> {
		self.key_down(instance, settings).await
	}

	async fn dial_up(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
	) -> OpenActionResult<()> {
		self.key_up(instance, settings).await
	}

	async fn dial_rotate(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
		ticks: i16,
		_pressed: bool,
	) -> OpenActionResult<()> {
		let input = if ticks < 0 {
			&settings.anticlockwise
		} else {
			&settings.clockwise
		};
		for _ in 0..ticks.abs() {
			if let Err(error) = execute_input(input.clone()).await {
				log::warn!("Failed to simulate input: {error}");
				instance
					.send_to_property_inspector(json!({ "error": error.to_string() }))
					.await?;
			} else if input.as_ref().is_some_and(|x| !x.trim().is_empty()) {
				instance
					.send_to_property_inspector(json!({ "error": Null }))
					.await?;
			}
		}
		Ok(())
	}
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
	use super::*;

	#[test]
	fn only_libei_transport_failures_reset_the_connection() {
		for message in [
			"Failed to flush libei context",
			"Failed to update libei context",
			"cannot simulate input: the EIS implementation disconnected the client",
		] {
			assert!(is_libei_connection_error(&InputError::Simulate(message)));
		}

		assert!(!is_libei_connection_error(&InputError::Simulate(
			"No protocol to simulate the input",
		)));
	}

	#[test]
	fn missing_backend_retries_only_during_portal_recovery() {
		let unsupported = InputError::Simulate("No protocol to simulate the input");
		assert!(!should_retry_portal(false, &unsupported));
		assert!(should_retry_portal(true, &unsupported));
		assert!(!should_retry_portal(
			true,
			&InputError::InvalidInput("bad key")
		));
	}
}
