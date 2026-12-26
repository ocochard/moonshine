//! Starts an application without a sandbox, and stops it. For targets without bubblewrap (which
//! needs Linux namespaces), such as FreeBSD.
//!
//! The application runs in a process group of its own, so stopping the session stops the
//! processes it forked too: SIGTERM to the group, SIGKILL after the configured stop timeout. It
//! sees the host's `/dev`, so every gamepad, and a profile only sets `HOME`.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;

use super::SandboxConfig;
use super::host_commands::HostCommands;
use super::output::{Priority, standard_io};
use crate::session::manager::SessionShutdownReason;

/// What to start.
pub(crate) struct LaunchSpec<'a> {
	#[allow(dead_code)]
	pub sandbox: &'a SandboxConfig,
	/// The application's name, for its log lines.
	pub name: &'a str,
	#[allow(dead_code)]
	pub session_name: &'a str,
	#[allow(dead_code)]
	pub device_name: &'a str,
	pub command: &'a [String],
	/// `KEY=value` entries; the whole environment of the application.
	pub envs: Vec<String>,
	/// The expanded, absolute working directory.
	pub working_directory: Option<String>,
	pub pre_commands: &'a [Vec<String>],
	pub post_commands: &'a [Vec<String>],
	pub stdout: &'a Option<String>,
	pub stderr: &'a Option<String>,
	#[allow(dead_code)]
	pub host_gamepads: bool,
	#[allow(dead_code)]
	pub steam_integration: bool,
	pub launch_timeout: Duration,
	#[allow(dead_code)]
	pub gamepads: usize,
	/// The profile's home folder, set as `HOME`.
	pub profile_home: Option<PathBuf>,
}

/// A running application. Dropping it stops the application.
pub(crate) struct SandboxedApplication {
	/// The process group of the application (its leader's PID).
	group: libc::pid_t,
	/// How long to wait for the application to stop before SIGKILL.
	stop_wait: Duration,
	stopping: Arc<AtomicBool>,
	exited: Arc<AtomicBool>,
	/// Dropped after the application stopped (fields drop after `drop`).
	_post_commands: PostCommands,
}

/// Runs the post commands when it drops.
struct PostCommands {
	host: HostCommands,
	commands: Vec<Vec<String>>,
}

impl Drop for PostCommands {
	fn drop(&mut self) {
		self.host.spawn_post(std::mem::take(&mut self.commands));
	}
}

impl SandboxedApplication {
	pub async fn spawn(spec: LaunchSpec<'_>, stop: ShutdownManager<SessionShutdownReason>) -> Result<Self, ()> {
		let (program, args) = spec
			.command
			.split_first()
			.ok_or_else(|| tracing::error!("Application command is empty."))?;
		let home = match &spec.profile_home {
			Some(profile) => {
				std::fs::create_dir_all(profile)
					.map_err(|e| tracing::error!("Cannot create the profile folder {}: {e}", profile.display()))?;
				profile.clone()
			},
			None => dirs::home_dir().ok_or_else(|| tracing::error!("Cannot find the home folder."))?,
		};
		let mut envs = spec.envs.clone();
		if spec.profile_home.is_some() {
			envs.push(format!("HOME={}", home.display()));
		}

		// The pre commands. The post commands run when this guard drops: after the application
		// stopped, or when the launch failed.
		let host_commands = HostCommands {
			name: spec.name.to_string(),
			envs: envs.clone(),
			working_directory: spec
				.working_directory
				.as_ref()
				.map(PathBuf::from)
				.unwrap_or_else(|| home.clone()),
			stdout: spec.stdout.clone(),
			stderr: spec.stderr.clone(),
		};
		let post_commands = PostCommands {
			host: host_commands.clone(),
			commands: spec.post_commands.to_vec(),
		};
		host_commands.run_pre(spec.pre_commands).await?;

		let mut command = tokio::process::Command::new(program);
		command
			.args(args)
			.env_clear()
			.current_dir(&host_commands.working_directory)
			.process_group(0);
		for entry in &envs {
			if let Some((key, value)) = entry.split_once('=') {
				command.env(key, value);
			}
		}
		command
			.stdin(Stdio::null())
			.stdout(standard_io(spec.stdout, spec.name, Priority::Info)?)
			.stderr(standard_io(spec.stderr, spec.name, Priority::Error)?);

		tracing::info!(command = ?spec.command, profile = ?spec.profile_home, "Launching application.");
		let mut child = command
			.spawn()
			.map_err(|e| tracing::error!("Failed to start application '{program}': {e}"))?;
		let group = child
			.id()
			.ok_or_else(|| tracing::error!("The application exited before Moonshine read its PID."))?
			as libc::pid_t;

		// Exit monitor.
		let stopping = Arc::new(AtomicBool::new(false));
		let exited = Arc::new(AtomicBool::new(false));
		let (early_tx, mut early_rx) = tokio::sync::oneshot::channel();
		{
			let (stopping, exited) = (stopping.clone(), exited.clone());
			tokio::spawn(async move {
				let status = child.wait().await;
				exited.store(true, Ordering::SeqCst);
				let _ = early_tx.send(status.as_ref().map(|status| *status).map_err(|e| e.to_string()));
				if !stopping.load(Ordering::SeqCst) {
					tracing::info!(?status, "Application exited; stopping session.");
					let _ = stop.trigger_shutdown(SessionShutdownReason::ApplicationStopped);
				}
			});
		}

		let application = Self {
			group,
			stop_wait: spec.sandbox.stop_timeout(),
			stopping,
			exited,
			_post_commands: post_commands,
		};

		// An application that exits right away failed to launch.
		if let Ok(status) = tokio::time::timeout(spec.launch_timeout, &mut early_rx).await {
			let status = match status {
				Ok(Ok(status)) => status.to_string(),
				Ok(Err(e)) => format!("an unknown status ({e})"),
				Err(_) => "an unknown status".to_string(),
			};
			let hint = match spec.stderr.as_deref() {
				None | Some("null") => " Set `stderr = \"inherit\"` for the application to see its output.",
				Some(_) => " See the application's stderr output for the reason.",
			};
			tracing::warn!(
				"The application exited within {} s of its launch, with {status}.{hint}",
				spec.launch_timeout.as_secs_f32()
			);
			return Err(());
		}
		tracing::info!("Application launched (pid={group}).");
		Ok(application)
	}
}

impl SandboxedApplication {
	/// What pauses the application's processes.
	pub fn suspender(&self) -> Suspender {
		Suspender { group: self.group }
	}
}

impl Drop for SandboxedApplication {
	fn drop(&mut self) {
		self.stopping.store(true, Ordering::SeqCst);
		// Paused processes would not stop on SIGTERM.
		let _ = self.suspender().resume();
		// The group also holds the processes the application forked, after it exited itself.
		// SAFETY: plain syscall.
		unsafe { libc::killpg(self.group, libc::SIGTERM) };
		let deadline = Instant::now() + self.stop_wait;
		while !self.exited.load(Ordering::SeqCst) && Instant::now() < deadline {
			std::thread::sleep(Duration::from_millis(50));
		}
		// SIGKILL whatever is left, the leader when it ignored SIGTERM, and the processes it forked.
		// SAFETY: plain syscall.
		if unsafe { libc::killpg(self.group, 0) } == 0 {
			if !self.exited.load(Ordering::SeqCst) {
				tracing::warn!("The application did not stop in time; killing it.");
			}
			// SAFETY: plain syscall.
			unsafe { libc::killpg(self.group, libc::SIGKILL) };
		}
		tracing::info!("Application stopped.");
	}
}

/// What pauses the application's process group (Quick Suspend): SIGSTOP to the group, SIGCONT to
/// go on. Cheap to clone; every clone pauses the same group.
#[derive(Clone, Debug)]
pub(crate) struct Suspender {
	group: libc::pid_t,
}

impl Suspender {
	/// The application's file system: the host's, as there is no sandbox.
	pub fn root(&self) -> PathBuf {
		PathBuf::from("/")
	}

	/// Pause the application's processes. Returns how many groups are paused.
	pub fn suspend(&self) -> std::io::Result<usize> {
		// SAFETY: plain syscall.
		if unsafe { libc::killpg(self.group, libc::SIGSTOP) } != 0 {
			return Err(std::io::Error::last_os_error());
		}
		Ok(1)
	}

	/// Let the application's processes go on.
	pub fn resume(&self) -> std::io::Result<()> {
		// SAFETY: plain syscall.
		if unsafe { libc::killpg(self.group, libc::SIGCONT) } != 0 {
			return Err(std::io::Error::last_os_error());
		}
		Ok(())
	}
}
