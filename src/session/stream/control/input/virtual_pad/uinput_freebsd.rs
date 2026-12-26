//! The FreeBSD transport: an evdev pad made through `/dev/uinput`.
//!
//! FreeBSD has no uhid, so the HID profiles cannot run. Its evdev shares Linux's event codes and
//! struct layouts, but not the ioctl numbers: `sys/ioccom.h` has a 13-bit length and the bit
//! setters are `_IOWINT`. Every pad is an Xbox pad with buttons, d-pad, sticks and triggers.
//! FreeBSD evdev has no force feedback, so the pad sends no feedback.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Mutex;

use super::{PadState, ProfileKind, buttons};

const IOCPARM_MASK: u64 = (1 << 13) - 1;
const IOC_VOID: u64 = 0x2000_0000;
const IOC_OUT: u64 = 0x4000_0000;
const IOC_IN: u64 = 0x8000_0000;

const fn ioc(inout: u64, num: u8, len: usize) -> u64 {
	inout | (((len as u64) & IOCPARM_MASK) << 16) | ((b'U' as u64) << 8) | (num as u64)
}

const UI_DEV_CREATE: u64 = ioc(IOC_VOID, 1, 0);
const UI_DEV_DESTROY: u64 = ioc(IOC_VOID, 2, 0);
const UI_DEV_SETUP: u64 = ioc(IOC_IN, 3, size_of::<UinputSetup>());
const UI_ABS_SETUP: u64 = ioc(IOC_IN, 4, size_of::<UinputAbsSetup>());
const SYSNAME_LEN: usize = 32;
const UI_GET_SYSNAME: u64 = ioc(IOC_OUT, 44, SYSNAME_LEN);
const UI_SET_EVBIT: u64 = ioc(IOC_VOID, 100, size_of::<libc::c_int>());
const UI_SET_KEYBIT: u64 = ioc(IOC_VOID, 101, size_of::<libc::c_int>());
const UI_SET_ABSBIT: u64 = ioc(IOC_VOID, 103, size_of::<libc::c_int>());
const UI_SET_PHYS: u64 = ioc(IOC_VOID, 108, 0);
const UI_SET_BSDUNIQ: u64 = ioc(IOC_VOID, 109, 0);

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const SYN_REPORT: u16 = 0;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_Z: u16 = 0x02;
const ABS_RX: u16 = 0x03;
const ABS_RY: u16 = 0x04;
const ABS_RZ: u16 = 0x05;
const ABS_HAT0X: u16 = 0x10;
const ABS_HAT0Y: u16 = 0x11;

const BUS_USB: u16 = 0x03;

/// Moonlight's button flags and the evdev keys of an Xbox pad.
const BUTTON_MAP: &[(u32, u16)] = &[
	(buttons::A, 0x130),              // BTN_SOUTH
	(buttons::B, 0x131),              // BTN_EAST
	(buttons::X, 0x133),              // BTN_NORTH
	(buttons::Y, 0x134),              // BTN_WEST
	(buttons::LEFT_SHOULDER, 0x136),  // BTN_TL
	(buttons::RIGHT_SHOULDER, 0x137), // BTN_TR
	(buttons::BACK, 0x13a),           // BTN_SELECT
	(buttons::START, 0x13b),          // BTN_START
	(buttons::HOME, 0x13c),           // BTN_MODE
	(buttons::LEFT_STICK, 0x13d),     // BTN_THUMBL
	(buttons::RIGHT_STICK, 0x13e),    // BTN_THUMBR
];

#[repr(C)]
struct InputId {
	bustype: u16,
	vendor: u16,
	product: u16,
	version: u16,
}

#[repr(C)]
struct InputAbsinfo {
	value: i32,
	minimum: i32,
	maximum: i32,
	fuzz: i32,
	flat: i32,
	resolution: i32,
}

#[repr(C)]
struct UinputSetup {
	id: InputId,
	name: [libc::c_char; 80],
	ff_effects_max: u32,
}

#[repr(C)]
struct UinputAbsSetup {
	code: u16,
	absinfo: InputAbsinfo,
}

#[repr(C)]
struct InputEvent {
	tv_sec: i64,
	tv_usec: i64,
	type_: u16,
	code: u16,
	value: i32,
}

const _: () = {
	assert!(size_of::<InputEvent>() == 24);
	assert!(size_of::<UinputSetup>() == 92);
	assert!(size_of::<UinputAbsSetup>() == 28);
};

fn check(result: libc::c_int) -> io::Result<()> {
	if result < 0 {
		Err(io::Error::last_os_error())
	} else {
		Ok(())
	}
}

fn c_string(value: &str) -> io::Result<std::ffi::CString> {
	std::ffi::CString::new(value).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

struct Device {
	fd: OwnedFd,
}

impl Device {
	fn open() -> io::Result<Self> {
		// SAFETY: plain open of a device node; the fd is owned from here on.
		let fd = unsafe {
			libc::open(
				c"/dev/uinput".as_ptr(),
				libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
			)
		};
		check(fd)?;
		// SAFETY: `fd` is a fresh descriptor that nothing else owns.
		Ok(Self {
			fd: unsafe { OwnedFd::from_raw_fd(fd) },
		})
	}

	fn set_bit(&self, request: u64, code: u16) -> io::Result<()> {
		// SAFETY: an `_IOWINT` ioctl takes an int by value.
		check(unsafe { libc::ioctl(self.fd.as_raw_fd(), request as _, libc::c_int::from(code)) })
	}

	/// `UI_SET_PHYS` and `UI_SET_BSDUNIQ` take the string's address by value.
	fn set_string(&self, request: u64, value: &str) -> io::Result<()> {
		let value = c_string(value)?;
		// SAFETY: the kernel copies the NUL-terminated string in before the call returns.
		check(unsafe { libc::ioctl(self.fd.as_raw_fd(), request as _, value.as_ptr()) })
	}

	fn abs_setup(&self, code: u16, minimum: i32, maximum: i32, fuzz: i32, flat: i32) -> io::Result<()> {
		let setup = UinputAbsSetup {
			code,
			absinfo: InputAbsinfo {
				value: 0,
				minimum,
				maximum,
				fuzz,
				flat,
				resolution: 0,
			},
		};
		// SAFETY: UI_ABS_SETUP reads a `struct uinput_abs_setup`.
		check(unsafe { libc::ioctl(self.fd.as_raw_fd(), UI_ABS_SETUP as _, &setup) })
	}

	fn create(&self, name: &str, phys: &str, uniq: &str) -> io::Result<()> {
		self.set_bit(UI_SET_EVBIT, EV_KEY)?;
		self.set_bit(UI_SET_EVBIT, EV_ABS)?;
		self.set_bit(UI_SET_EVBIT, EV_SYN)?;
		for &(_, code) in BUTTON_MAP {
			self.set_bit(UI_SET_KEYBIT, code)?;
		}
		for code in [ABS_HAT0X, ABS_HAT0Y] {
			self.set_bit(UI_SET_ABSBIT, code)?;
			self.abs_setup(code, -1, 1, 0, 0)?;
		}
		for code in [ABS_X, ABS_Y, ABS_RX, ABS_RY] {
			self.set_bit(UI_SET_ABSBIT, code)?;
			self.abs_setup(code, -32768, 32767, 16, 128)?;
		}
		for code in [ABS_Z, ABS_RZ] {
			self.set_bit(UI_SET_ABSBIT, code)?;
			self.abs_setup(code, 0, 255, 0, 0)?;
		}
		self.set_string(UI_SET_PHYS, phys)?;
		self.set_string(UI_SET_BSDUNIQ, uniq)?;

		let mut setup = UinputSetup {
			id: InputId {
				bustype: BUS_USB,
				vendor: 0x045e,
				product: 0x02dd,
				version: 0x0100,
			},
			name: [0; 80],
			ff_effects_max: 0,
		};
		for (dst, src) in setup.name.iter_mut().take(79).zip(name.bytes()) {
			*dst = src as libc::c_char;
		}
		// SAFETY: UI_DEV_SETUP reads a `struct uinput_setup`.
		check(unsafe { libc::ioctl(self.fd.as_raw_fd(), UI_DEV_SETUP as _, &setup) })?;
		// SAFETY: UI_DEV_CREATE takes no argument.
		check(unsafe { libc::ioctl(self.fd.as_raw_fd(), UI_DEV_CREATE as _) })
	}

	/// The event node, such as `event5`.
	fn sysname(&self) -> io::Result<String> {
		let mut buffer = [0u8; SYSNAME_LEN];
		// SAFETY: UI_GET_SYSNAME writes at most `SYSNAME_LEN` bytes, NUL-terminated.
		check(unsafe { libc::ioctl(self.fd.as_raw_fd(), UI_GET_SYSNAME as _, buffer.as_mut_ptr()) })?;
		let end = buffer.iter().position(|&b| b == 0).unwrap_or(SYSNAME_LEN);
		Ok(String::from_utf8_lossy(&buffer[..end]).into_owned())
	}

	fn emit(&self, type_: u16, code: u16, value: i32) {
		let event = InputEvent {
			tv_sec: 0,
			tv_usec: 0,
			type_,
			code,
			value,
		};
		// SAFETY: writes one plain `struct input_event`; the kernel stamps the time.
		let written = unsafe { libc::write(self.fd.as_raw_fd(), (&raw const event).cast(), size_of::<InputEvent>()) };
		if written < 0 {
			tracing::trace!("Failed to write a uinput event: {}", io::Error::last_os_error());
		}
	}
}

impl Drop for Device {
	fn drop(&mut self) {
		// SAFETY: UI_DEV_DESTROY takes no argument; harmless on a device never created.
		unsafe { libc::ioctl(self.fd.as_raw_fd(), UI_DEV_DESTROY as _) };
	}
}

/// evdev's Y axes point down; Moonlight's point up.
fn invert(value: i16) -> i32 {
	(-i32::from(value)).min(32767)
}

fn hat(state: &PadState, negative: u32, positive: u32) -> i32 {
	i32::from(state.pressed(positive)) - i32::from(state.pressed(negative))
}

/// A virtual pad. Dropping it removes the device.
pub(crate) struct VirtualPad {
	device: Device,
	node: String,
	state: Mutex<PadState>,
}

impl VirtualPad {
	/// Create a pad. `mac` becomes the device's `uniq`. Every profile is an Xbox pad here, and
	/// `on_feedback` never runs.
	pub fn new(
		kind: ProfileKind,
		name: &str,
		phys: &str,
		mac: [u8; 6],
		_on_feedback: impl Fn(super::Feedback) + Send + 'static,
	) -> io::Result<Self> {
		let device = Device::open()?;
		let uniq = mac.map(|b| format!("{b:02x}")).join(":");
		device.create(name, phys, &uniq)?;
		let node = format!("/dev/input/{}", device.sysname()?);
		if kind != ProfileKind::XboxOne {
			tracing::debug!(profile = ?kind, "FreeBSD emulates every pad as an Xbox pad.");
		}
		Ok(Self {
			device,
			node,
			state: Mutex::new(PadState::default()),
		})
	}

	/// Change the state and send what changed.
	pub fn update(&self, change: impl FnOnce(&mut PadState)) {
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		let before = state.clone();
		change(&mut state);
		let device = &self.device;
		let mut changed = false;
		let mut abs = |code, old: i32, new: i32| {
			if old != new {
				device.emit(EV_ABS, code, new);
				changed = true;
			}
		};
		abs(ABS_X, i32::from(before.left_stick.0), i32::from(state.left_stick.0));
		abs(ABS_Y, invert(before.left_stick.1), invert(state.left_stick.1));
		abs(ABS_RX, i32::from(before.right_stick.0), i32::from(state.right_stick.0));
		abs(ABS_RY, invert(before.right_stick.1), invert(state.right_stick.1));
		abs(ABS_Z, i32::from(before.left_trigger), i32::from(state.left_trigger));
		abs(ABS_RZ, i32::from(before.right_trigger), i32::from(state.right_trigger));
		abs(
			ABS_HAT0X,
			hat(&before, buttons::LEFT, buttons::RIGHT),
			hat(&state, buttons::LEFT, buttons::RIGHT),
		);
		abs(
			ABS_HAT0Y,
			hat(&before, buttons::UP, buttons::DOWN),
			hat(&state, buttons::UP, buttons::DOWN),
		);
		for &(flag, code) in BUTTON_MAP {
			if before.pressed(flag) != state.pressed(flag) {
				device.emit(EV_KEY, code, i32::from(state.pressed(flag)));
				changed = true;
			}
		}
		if changed {
			device.emit(EV_SYN, SYN_REPORT, 0);
		}
	}

	/// The pad's event node.
	pub fn nodes(&self) -> Vec<String> {
		vec![self.node.clone()]
	}
}
