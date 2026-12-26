//! Where an application's and its host commands' output goes: a file, Moonshine's own output, or
//! the journal.

use std::os::fd::OwnedFd;
use std::process::Stdio;

/// journald's socket for output streams (what `systemd-cat` and systemd's own units use).
const JOURNAL_STREAM_SOCKET: &str = "/run/systemd/journal/stdout";

/// The syslog priority of the lines of an output stream in the journal.
#[derive(Clone, Copy)]
pub(super) enum Priority {
	Error = 3,
	Info = 6,
}

/// Map a systemd `StandardOutput`/`StandardError` value to a file for the application. The journal values
/// connect to journald's stream socket, with `identifier` as the lines' `SYSLOG_IDENTIFIER`.
pub(super) fn standard_io(value: &Option<String>, identifier: &str, priority: Priority) -> Result<Stdio, ()> {
	let Some(value) = value.as_deref() else {
		return Ok(Stdio::null());
	};
	let open = |path: &str, append: bool, truncate: bool| -> Result<Stdio, ()> {
		std::fs::OpenOptions::new()
			.create(true)
			.write(true)
			.append(append)
			.truncate(truncate)
			.open(path)
			.map(Stdio::from)
			.map_err(|e| tracing::error!("Cannot open the output file {path}: {e}"))
	};
	if let Some(path) = value.strip_prefix("file:") {
		return open(path, false, false);
	}
	if let Some(path) = value.strip_prefix("append:") {
		return open(path, true, false);
	}
	if let Some(path) = value.strip_prefix("truncate:") {
		return open(path, false, true);
	}
	if value == "null" {
		return Ok(Stdio::null());
	}
	// systemd sends "kmsg" and "syslog" to the journal too.
	if ["journal", "kmsg", "syslog"]
		.iter()
		.any(|prefix| value.starts_with(prefix))
	{
		match journal_stream(identifier, priority) {
			Ok(stream) => return Ok(Stdio::from(OwnedFd::from(stream))),
			Err(e) => {
				tracing::debug!("Cannot connect to the journal ({e}); the output goes to Moonshine's own output.")
			},
		}
	} else if value != "inherit" {
		tracing::debug!("Output \"{value}\" in the sandbox goes to Moonshine's own output.");
	}
	Ok(Stdio::inherit())
}

/// Open an output stream to journald. The header is the one of journald's stdout protocol: the
/// identifier, the unit (empty: journald takes it from the cgroup), the priority, and four flags
/// (level prefix, forward to syslog, kmsg, console).
fn journal_stream(identifier: &str, priority: Priority) -> std::io::Result<std::os::unix::net::UnixStream> {
	use std::io::Write;
	let mut stream = std::os::unix::net::UnixStream::connect(JOURNAL_STREAM_SOCKET)?;
	stream.shutdown(std::net::Shutdown::Read)?;
	let identifier: String = identifier.chars().filter(|c| !c.is_control()).collect();
	write!(stream, "{identifier}\n\n{}\n0\n0\n0\n0\n", priority as u8)?;
	Ok(stream)
}
