//! FreeBSD session audio: the applications play into virtual_oss(8)'s loopback device and
//! Moonshine reads the mix back from it.
//!
//! FreeBSD's SDL and OpenAL Soft packages speak only OSS, and its PipeWire cannot read OSS, so the
//! session's PipeWire would hear nothing. This takes [`super::pipewire::PipeWireAudio`]'s place
//! with the same API. The device runs at its own clock and sends silence when nothing plays; there
//! is no microphone.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::Instant;

use async_shutdown::ShutdownManager;

use super::microphone::Microphone;
use super::tee::AudioTee;
use super::{AudioChannels, AudioFrame, DEFAULT_CLOCK_RATE_HZ, SINK_SAMPLE_RATE};
use crate::session::manager::SessionShutdownReason;

/// The loopback device of the default `virtual_oss_dsp` flags (`-l dsp.loop`).
pub(crate) const LOOP_DEVICE: &str = "/dev/dsp.loop";

/// How long a read may block, so the thread sees a shutdown.
const POLL_TIMEOUT_MS: libc::c_int = 100;

const AFMT_S16_LE: libc::c_int = 0x10;

/// `_IOWR('P', num, int)` (sys/soundcard.h, sys/ioccom.h).
const fn iowr_int(num: u8) -> libc::c_ulong {
	0xC000_0000
		| ((size_of::<libc::c_int>() as libc::c_ulong) << 16)
		| ((b'P' as libc::c_ulong) << 8)
		| num as libc::c_ulong
}

const SNDCTL_DSP_SPEED: libc::c_ulong = iowr_int(2);
const SNDCTL_DSP_SETFMT: libc::c_ulong = iowr_int(5);
const SNDCTL_DSP_CHANNELS: libc::c_ulong = iowr_int(6);

/// The session's audio: the open loopback device.
pub(crate) struct OssLoopAudio {
	fd: OwnedFd,
	/// The device's channel count, which can differ from the session's.
	device_channels: usize,
	stop: ShutdownManager<SessionShutdownReason>,
}

impl OssLoopAudio {
	/// Open the loopback device in `channels`. The session folder is unused.
	pub fn start(
		_session_dir: &Path,
		channels: AudioChannels,
		microphone: bool,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, String> {
		if microphone {
			tracing::warn!("No microphone on FreeBSD: the client's microphone is not played.");
		}
		let fd = open(LOOP_DEVICE)?;
		set_int(&fd, SNDCTL_DSP_SETFMT, AFMT_S16_LE, "format")?;
		let device_channels = set_int(&fd, SNDCTL_DSP_CHANNELS, channels as libc::c_int, "channels")?;
		set_int(&fd, SNDCTL_DSP_SPEED, SINK_SAMPLE_RATE as libc::c_int, "rate")?;
		Ok(Self {
			fd,
			device_channels: device_channels.max(1) as usize,
			stop,
		})
	}

	/// Nothing listens here: applications reach the device through `AUDIODEV`.
	pub fn socket(&self) -> PathBuf {
		PathBuf::from("/dev/null")
	}

	/// Nothing listens here either; it keeps `PULSE_SERVER` well-formed.
	pub fn pulse_socket(&self) -> PathBuf {
		PathBuf::from("/dev/null")
	}

	/// Read the device on a thread of its own and send frames of `packet_duration_ms`.
	pub fn run(
		self,
		channels: AudioChannels,
		packet_duration_ms: u32,
		frame_tx: crossbeam_channel::Sender<AudioFrame>,
		frame_recycle_rx: crossbeam_channel::Receiver<AudioFrame>,
		tee: AudioTee,
		_microphone: Option<Microphone>,
	) -> Result<(), String> {
		let rate = match packet_duration_ms {
			5 | 10 => 1000 / packet_duration_ms,
			_ => DEFAULT_CLOCK_RATE_HZ,
		};
		let frames = (SINK_SAMPLE_RATE / rate) as usize;
		std::thread::Builder::new()
			.name("oss-loop".into())
			.spawn(move || {
				let stop = self.stop.clone();
				let _delay = stop.delay_shutdown_token();
				let output = Output {
					channels: channels as usize,
					frames,
					frame_tx,
					frame_recycle_rx,
					tee,
				};
				if let Err(e) = self.read(&output) {
					tracing::error!("Failed to read {LOOP_DEVICE}: {e}");
					let _ = stop.trigger_shutdown(SessionShutdownReason::AudioServerStopped);
				}
			})
			.map(|_| ())
			.map_err(|e| format!("cannot start the audio thread: {e}"))
	}

	fn read(&self, output: &Output) -> std::io::Result<()> {
		let fd = self.fd.as_raw_fd();
		let mut bytes = vec![0u8; output.frames * self.device_channels * 2];
		let epoch = Instant::now();
		while !self.stop.is_shutdown_triggered() {
			if !readable(fd)? {
				continue;
			}
			if !read_full(fd, &mut bytes, &self.stop)? {
				return Ok(());
			}
			let mut frame = output.frame_recycle_rx.try_recv().unwrap_or(AudioFrame {
				buf: Vec::new(),
				capture_ts_ms: 0,
			});
			frame.buf.clear();
			frame.buf.resize(output.frames * output.channels, 0.0);
			// Missing channels stay silent; extra ones are dropped.
			let shared = output.channels.min(self.device_channels);
			for (out, input) in frame
				.buf
				.chunks_exact_mut(output.channels)
				.zip(bytes.chunks_exact(self.device_channels * 2))
			{
				for (sample, pair) in out[..shared].iter_mut().zip(input.chunks_exact(2)) {
					*sample = f32::from(i16::from_le_bytes([pair[0], pair[1]])) / 32768.0;
				}
			}
			frame.capture_ts_ms = epoch.elapsed().as_millis() as u64;
			// The guests' encoders get a copy first; the owner's gets the frame itself. A full
			// channel drops the frame: the encoder waits for the stream to start.
			output.tee.copy(&frame);
			if let Err(crossbeam_channel::TrySendError::Disconnected(_)) = output.frame_tx.try_send(frame) {
				return Ok(());
			}
		}
		Ok(())
	}
}

struct Output {
	channels: usize,
	frames: usize,
	frame_tx: crossbeam_channel::Sender<AudioFrame>,
	frame_recycle_rx: crossbeam_channel::Receiver<AudioFrame>,
	tee: AudioTee,
}

fn open(path: &str) -> Result<OwnedFd, String> {
	let c_path = std::ffi::CString::new(path).map_err(|e| e.to_string())?;
	// SAFETY: a NUL-terminated path; the descriptor is owned from here on.
	let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
	if fd < 0 {
		let e = std::io::Error::last_os_error();
		return Err(match e.raw_os_error() {
			Some(libc::ENOENT) => format!(
				"{path} is missing. Start virtual_oss(8), whose default flags create it: \
				 `service virtual_oss enable && service virtual_oss start`"
			),
			_ => format!("cannot open {path}: {e}"),
		});
	}
	// SAFETY: a fresh descriptor that nothing else owns.
	Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// One `_IOWR` int ioctl. Returns the value the driver chose.
fn set_int(fd: &OwnedFd, request: libc::c_ulong, want: libc::c_int, what: &str) -> Result<libc::c_int, String> {
	let mut value = want;
	// SAFETY: the request reads and writes one int.
	if unsafe { libc::ioctl(fd.as_raw_fd(), request, &raw mut value) } < 0 {
		return Err(format!(
			"cannot set the {what} of {LOOP_DEVICE}: {}",
			std::io::Error::last_os_error()
		));
	}
	if value != want {
		tracing::warn!("{LOOP_DEVICE}: asked for {what} {want}, got {value}.");
	}
	Ok(value)
}

fn readable(fd: RawFd) -> std::io::Result<bool> {
	let mut poll = libc::pollfd {
		fd,
		events: libc::POLLIN,
		revents: 0,
	};
	// SAFETY: one pollfd that lives through the call.
	match unsafe { libc::poll(&raw mut poll, 1, POLL_TIMEOUT_MS) } {
		0 => Ok(false),
		n if n > 0 => {
			if poll.revents & libc::POLLIN == 0 {
				return Err(std::io::Error::other(format!("poll events {:#x}", poll.revents)));
			}
			Ok(true)
		},
		_ => {
			let e = std::io::Error::last_os_error();
			if e.kind() == std::io::ErrorKind::Interrupted {
				Ok(false)
			} else {
				Err(e)
			}
		},
	}
}

/// Fill `buffer`. Returns `false` at the end of the device or on a shutdown.
fn read_full(fd: RawFd, buffer: &mut [u8], stop: &ShutdownManager<SessionShutdownReason>) -> std::io::Result<bool> {
	let mut filled = 0;
	while filled < buffer.len() {
		// SAFETY: the rest of `buffer` is writable.
		let n = unsafe { libc::read(fd, buffer[filled..].as_mut_ptr().cast(), buffer.len() - filled) };
		if n < 0 {
			let e = std::io::Error::last_os_error();
			if e.kind() == std::io::ErrorKind::Interrupted {
				continue;
			}
			return Err(e);
		}
		if n == 0 || stop.is_shutdown_triggered() {
			return Ok(false);
		}
		filled += n as usize;
	}
	Ok(true)
}

#[cfg(test)]
mod tests {
	use std::io::Write;
	use std::time::Duration;

	use super::*;

	/// A tone played into the loopback, as an application does, comes out in the frames. Needs
	/// virtual_oss(8) with its default loopback: run it with `--ignored`.
	#[test]
	#[ignore]
	fn the_loopback_carries_the_sound() {
		let stop = ShutdownManager::new();
		let audio = OssLoopAudio::start(Path::new("/tmp"), AudioChannels::Stereo, false, stop.clone()).unwrap();
		let (frame_tx, frame_rx) = crossbeam_channel::bounded(512);
		let (_recycle_tx, recycle_rx) = crossbeam_channel::bounded(3);
		audio
			.run(
				AudioChannels::Stereo,
				10,
				frame_tx,
				recycle_rx,
				AudioTee::default(),
				None,
			)
			.unwrap();

		let player = std::thread::spawn(|| {
			let mut device = std::fs::OpenOptions::new().write(true).open(LOOP_DEVICE).unwrap();
			let fd = unsafe { OwnedFd::from_raw_fd(libc::dup(device.as_raw_fd())) };
			set_int(&fd, SNDCTL_DSP_SETFMT, AFMT_S16_LE, "format").unwrap();
			set_int(&fd, SNDCTL_DSP_CHANNELS, 2, "channels").unwrap();
			set_int(&fd, SNDCTL_DSP_SPEED, SINK_SAMPLE_RATE as libc::c_int, "rate").unwrap();
			let mut bytes = Vec::new();
			for n in 0..SINK_SAMPLE_RATE {
				let value =
					(16384.0 * (n as f32 * 440.0 * std::f32::consts::TAU / SINK_SAMPLE_RATE as f32).sin()) as i16;
				bytes.extend_from_slice(&value.to_le_bytes());
				bytes.extend_from_slice(&value.to_le_bytes());
			}
			device.write_all(&bytes).unwrap();
		});

		let started = Instant::now();
		let mut loudest = 0.0f32;
		while started.elapsed() < Duration::from_secs(3) {
			if let Ok(frame) = frame_rx.recv_timeout(Duration::from_millis(100)) {
				assert_eq!(frame.buf.len(), 480 * 2);
				loudest = frame.buf.iter().fold(loudest, |max, s| max.max(s.abs()));
			}
		}
		player.join().unwrap();
		stop.trigger_shutdown(SessionShutdownReason::UserStopped).ok();
		eprintln!("loudest sample: {loudest}");
		assert!(loudest > 0.3, "the tone peaked at {loudest}");
	}
}
