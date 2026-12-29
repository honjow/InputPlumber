use std::{error::Error, ffi::CString};

use hidapi::HidDevice;
use packed_struct::PackedStruct;

use crate::drivers::legion_go::{default_event_filter, hid_lenovo_go_filter};
use crate::udev::device::UdevDevice;

use super::{
    event::{
        AxisEvent, BinaryInput, Event, GamepadButtonEvent, ImuAxisInput, JoyAxisInput,
        MouseWheelInput, TriggerEvent, TriggerInput,
    },
    hid_report::{ConnectedState, GamepadMode, XInputDataReport},
    GO2_PIDS, GP_IID, TIMEOUT, VID, XINPUT_COMMAND_ID, XINPUT_DATA, XINPUT_PACKET_SIZE,
};

/// Legion Go hardware generation
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegionGoGen {
    Gen1,
    Gen2,
}

// Checks DMI to determine hardware generation. Self contained implementation
// avoids dependence on InputPlumber imports.
pub fn get_legion_go_gen() -> Result<LegionGoGen, Box<dyn Error + Send + Sync>> {
    let product_name = std::fs::read_to_string("/sys/class/dmi/id/product_name")
        .unwrap_or_default()
        .replace('\n', "");
    match product_name.as_str() {
        // Legion Go, see 50-legion_go.yaml.
        "83E1" => Ok(LegionGoGen::Gen1),
        // Legion Go 2, see 50-legion_go_2.yaml.
        "83N0" | "83N1" => Ok(LegionGoGen::Gen2),
        _ => Err(format!("unknown Legion Go DMI product name: {product_name}").into()),
    }
}

pub struct Driver {
    /// HIDRAW device instance
    hid_device: HidDevice,
    /// Udev device instance
    udev_device: UdevDevice,
    /// List of events that should not be generated
    filtered_events: Vec<Event>,
    /// State for the internal gamepad controller
    state: Option<XInputDataReport>,
    /// Hardware generation of this device
    gen: LegionGoGen,
}

impl Driver {
    pub fn new(udev_device: UdevDevice) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let fmtpath = udev_device.devnode().clone();
        let path = CString::new(fmtpath.clone())?;
        let api = hidapi::HidApi::new()?;
        let hid_device = api.open_path(&path)?;
        let info = hid_device.get_device_info()?;

        if info.vendor_id() != VID
            || !GO2_PIDS.contains(&info.product_id())
            || info.interface_number() != GP_IID
        {
            return Err(format!("Device '{fmtpath}' is not a Legion Go S Controller").into());
        }

        Ok(Self {
            udev_device,
            hid_device,
            filtered_events: Default::default(),
            gen: get_legion_go_gen()?,
            state: None,
        })
    }

    pub fn update_filtered_events(&mut self, events: Vec<Event>) {
        self.filtered_events = events;
    }

    fn emit_filtered(filtered: &[Event], events: &mut Vec<Event>, event: Event) {
        if !filtered.iter().any(|f| f.variant_eq(&event)) {
            events.push(event);
        }
    }

    pub fn gen(&self) -> LegionGoGen {
        self.gen
    }

    pub fn get_default_event_filter(&self) -> Result<Vec<Event>, Box<dyn Error + Send + Sync>> {
        let device = self.udev_device.get_device()?;
        let Some(parent) = device.parent() else {
            return Ok(default_event_filter());
        };

        let Some(driver) = parent.driver() else {
            return Ok(default_event_filter());
        };

        let Some(driver) = driver.to_str() else {
            return Ok(default_event_filter());
        };

        let filtered_events = match driver {
            "hid-lenovo-go" => hid_lenovo_go_filter(),
            _ => default_event_filter(),
        };

        Ok(filtered_events)
    }

    /// Poll the device and read input reports
    pub fn poll(&mut self) -> Result<Vec<Event>, Box<dyn Error + Send + Sync>> {
        // Read data from the device into a buffer
        let mut buf = [0; XINPUT_PACKET_SIZE];
        let bytes_read = self.hid_device.read_timeout(&mut buf[..], TIMEOUT)?;

        if bytes_read > XINPUT_PACKET_SIZE {
            return Err("Invalid packet size for X-Input Data.".into());
        }

        let report_id = buf[0];
        let command_id = buf[2];

        // Configuration event responses happen on the same endpoint. If this data packet isn't
        // specifically xinput data it can crash the driver, so block it.
        if command_id != XINPUT_COMMAND_ID {
            //log::trace!("Got event that isn't xinput data, skipping");
            return Ok(vec![]);
        }
        let slice = &buf[..bytes_read];
        //log::trace!("Got Report ID: {report_id}");
        //log::trace!("Got Report Size: {bytes_read}");
        //log::trace!("Raw Data: {:02x?}", buf);

        let events = match report_id {
            XINPUT_DATA => {
                if bytes_read != XINPUT_PACKET_SIZE {
                    return Err("Invalid packet size for X-Input Data.".into());
                }
                // Handle the incoming input report
                let sized_buf = slice.try_into()?;

                self.handle_xinput_report(sized_buf)?
            }
            _ => {
                //log::trace!("Invalid Report ID.");
                let events = vec![];
                events
            }
        };

        Ok(events)
    }

    /// Unpacks the buffer into a [XinputDataReport] structure and updates
    /// the internal xinput_state
    fn handle_xinput_report(
        &mut self,
        buf: [u8; XINPUT_PACKET_SIZE],
    ) -> Result<Vec<Event>, Box<dyn Error + Send + Sync>> {
        let input_report = XInputDataReport::unpack(&buf)?;

        // Print input report for debugging
        //log::debug!("--- Input report ---");
        //log::debug!("{input_report}");
        //log::debug!(" ---- End Report ----");

        // Update the state
        let old_state = self.update_xinput_state(input_report);

        // Translate the state into a stream of input events
        let events = self.translate_xinput(old_state);

        Ok(events)
    }

    /// Update gamepad state
    fn update_xinput_state(&mut self, input_report: XInputDataReport) -> Option<XInputDataReport> {
        let old_state = self.state;
        self.state = Some(input_report);
        old_state
    }

    /// One handle's raw accelerometer axes, sign-corrected so both handles agree.
    fn get_accel_raw(state: &XInputDataReport, right: bool) -> (i32, i32, i32) {
        let (x, y, z) = if right {
            (
                state.right_accel_x,
                state.right_accel_y,
                state.right_accel_z,
            )
        } else {
            (state.left_accel_x, state.left_accel_y, state.left_accel_z)
        };
        let z: i32 = if right { i32::from(z) } else { -i32::from(z) };

        (-i32::from(x), -i32::from(y), z)
    }

    /// One handle's raw gyroscope axes, sign-corrected so both handles agree.
    fn get_gyro_raw(gen: LegionGoGen, state: &XInputDataReport, right: bool) -> (i32, i32, i32) {
        let (x, y, z) = if right {
            (state.right_gyro_x, state.right_gyro_y, state.right_gyro_z)
        } else {
            (state.left_gyro_x, state.left_gyro_y, state.left_gyro_z)
        };
        let z_sign: i32 = match (gen, right) {
            (LegionGoGen::Gen2, _) => -1,
            (LegionGoGen::Gen1, true) => -1,
            (LegionGoGen::Gen1, false) => 1,
        };

        (-i32::from(x), -i32::from(y), z_sign * i32::from(z))
    }

    /// Map accelerometer axes onto the pitch, roll and yaw of the report.
    fn get_accel_corrected(axes: (i32, i32, i32)) -> ImuAxisInput {
        let (x, y, z) = axes;
        let (pitch, roll, yaw) = (x, -z, y);

        ImuAxisInput {
            pitch: pitch as i16,
            roll: roll as i16,
            yaw: yaw as i16,
        }
    }

    /// Map gyroscope axes onto the pitch, roll and yaw of the report.
    fn get_gyro_corrected(axes: (i32, i32, i32)) -> ImuAxisInput {
        let (x, y, z) = axes;

        ImuAxisInput {
            pitch: x as i16,
            roll: z as i16,
            yaw: y as i16,
        }
    }

    /// Average the handles that report attached, so a detached half cannot halve it.
    fn average_attached(handles: &[(i32, i32, i32)]) -> Option<(i32, i32, i32)> {
        if handles.is_empty() {
            return None;
        }

        let count = handles.len() as i32;
        let x = handles.iter().map(|handle| handle.0).sum::<i32>() / count;
        let y = handles.iter().map(|handle| handle.1).sum::<i32>() / count;
        let z = handles.iter().map(|handle| handle.2).sum::<i32>() / count;

        Some((x, y, z))
    }

    /// Translate the state into individual events
    fn translate_xinput(&mut self, old_state: Option<XInputDataReport>) -> Vec<Event> {
        Self::translate_xinput_state(self.state, old_state, &self.filtered_events, self.gen)
    }

    // Keep the upstream generation-specific frame transforms replayable without HID hardware.
    fn translate_xinput_state(
        state: Option<XInputDataReport>,
        old_state: Option<XInputDataReport>,
        filtered_events: &[Event],
        gen: LegionGoGen,
    ) -> Vec<Event> {
        let mut events = Vec::new();
        let Some(state) = state else {
            return events;
        };

        // Translate state changes into events if they have changed
        if let Some(old_state) = old_state {
            if state.gamepad_mode != old_state.gamepad_mode {
                log::debug!(
                    "Gamepad mode changed from {} to {}",
                    old_state.gamepad_mode,
                    state.gamepad_mode
                );
            }

            if state.gamepad_mode == GamepadMode::Fps {
                //log::debug!("In FPS Mode, rejecting gamepad input.");
                if state.legion != old_state.legion {
                    Self::emit_filtered(
                        filtered_events,
                        &mut events,
                        Event::GamepadButton(GamepadButtonEvent::Legion(BinaryInput {
                            pressed: state.legion,
                        })),
                    );
                }
                if state.quick_access != old_state.quick_access {
                    Self::emit_filtered(
                        filtered_events,
                        &mut events,
                        Event::GamepadButton(GamepadButtonEvent::QuickAccess(BinaryInput {
                            pressed: state.quick_access,
                        })),
                    );
                }
                return events;
            }

            // Binary Events
            if state.a != old_state.a {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::A(BinaryInput { pressed: state.a })),
                );
            }
            if state.b != old_state.b {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::B(BinaryInput { pressed: state.b })),
                );
            }
            if state.x != old_state.x {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::X(BinaryInput { pressed: state.x })),
                );
            }
            if state.y != old_state.y {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::Y(BinaryInput { pressed: state.y })),
                );
            }
            if state.menu != old_state.menu {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::Menu(BinaryInput {
                        pressed: state.menu,
                    })),
                );
            }
            if state.view != old_state.view {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::View(BinaryInput {
                        pressed: state.view,
                    })),
                );
            }
            if state.legion != old_state.legion {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::Legion(BinaryInput {
                        pressed: state.legion,
                    })),
                );
            }
            if state.quick_access != old_state.quick_access {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::QuickAccess(BinaryInput {
                        pressed: state.quick_access,
                    })),
                );
            }
            if state.down != old_state.down {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::DPadDown(BinaryInput {
                        pressed: state.down,
                    })),
                );
            }
            if state.up != old_state.up {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::DPadUp(BinaryInput {
                        pressed: state.up,
                    })),
                );
            }
            if state.left != old_state.left {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::DPadLeft(BinaryInput {
                        pressed: state.left,
                    })),
                );
            }
            if state.right != old_state.right {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::DPadRight(BinaryInput {
                        pressed: state.right,
                    })),
                );
            }
            if state.lb != old_state.lb {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::LB(BinaryInput { pressed: state.lb })),
                );
            }
            if state.rb != old_state.rb {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::RB(BinaryInput { pressed: state.rb })),
                );
            }
            if state.d_trigger_l != old_state.d_trigger_l {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::DTriggerL(BinaryInput {
                        pressed: state.d_trigger_l,
                    })),
                );
            }
            if state.d_trigger_r != old_state.d_trigger_r {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::DTriggerR(BinaryInput {
                        pressed: state.d_trigger_r,
                    })),
                );
            }
            if state.m1 != old_state.m1 {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::M1(BinaryInput { pressed: state.m1 })),
                );
            }
            if state.m2 != old_state.m2 {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::M2(BinaryInput { pressed: state.m2 })),
                );
            }
            if state.m3 != old_state.m3 {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::M3(BinaryInput { pressed: state.m3 })),
                );
            }
            if state.y1 != old_state.y1 {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::Y1(BinaryInput { pressed: state.y1 })),
                );
            }
            if state.y2 != old_state.y2 {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::Y2(BinaryInput { pressed: state.y2 })),
                );
            }
            if state.y3 != old_state.y3 {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::Y3(BinaryInput { pressed: state.y3 })),
                );
            }
            if state.mouse_click != old_state.mouse_click {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::MouseClick(BinaryInput {
                        pressed: state.mouse_click,
                    })),
                );
            }
            if state.show_desktop != old_state.show_desktop {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::ShowDesktop(BinaryInput {
                        pressed: state.show_desktop,
                    })),
                );
            }
            if state.alt_tab != old_state.alt_tab {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::AltTab(BinaryInput {
                        pressed: state.alt_tab,
                    })),
                );
            }
            if state.thumb_l != old_state.thumb_l {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::ThumbL(BinaryInput {
                        pressed: state.thumb_l,
                    })),
                );
            }
            if state.thumb_r != old_state.thumb_r {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::GamepadButton(GamepadButtonEvent::ThumbR(BinaryInput {
                        pressed: state.thumb_r,
                    })),
                );
            }

            // Axis events
            if state.l_stick_x != old_state.l_stick_x || state.l_stick_y != old_state.l_stick_y {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::Axis(AxisEvent::LStick(JoyAxisInput {
                        x: state.l_stick_x,
                        y: state.l_stick_y,
                    })),
                );
            }
            if state.r_stick_x != old_state.r_stick_x || state.r_stick_y != old_state.r_stick_y {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::Axis(AxisEvent::RStick(JoyAxisInput {
                        x: state.r_stick_x,
                        y: state.r_stick_y,
                    })),
                );
            }

            if state.a_trigger_l != old_state.a_trigger_l {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::Trigger(TriggerEvent::ATriggerL(TriggerInput {
                        value: state.a_trigger_l,
                    })),
                );
            }
            if state.a_trigger_r != old_state.a_trigger_r {
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::Trigger(TriggerEvent::ATriggerR(TriggerInput {
                        value: state.a_trigger_r,
                    })),
                );
            }
            if state.mouse_z != old_state.mouse_z {
                log::trace!(
                    "Raw scroll wheel value: {:b}, {}",
                    state.mouse_z,
                    !state.mouse_z
                );
                let value = state.mouse_z.wrapping_sub(128) as i8;
                let value = match value {
                    64..=127 => value - 127 - 1,
                    v => v,
                };

                log::trace!("Normalized scroll wheel value: {value}");
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::Trigger(TriggerEvent::MouseWheel(MouseWheelInput { value })),
                );
            }

            // IMU Events
            if state.l_con_state != old_state.l_con_state
                || state.r_con_state != old_state.r_con_state
            {
                log::trace!("Left controller connected state: {:?}", state.l_con_state);
                log::trace!("Right controller connected state: {:?}", state.r_con_state);
            }
            let left_attached = state.l_con_state == ConnectedState::Attached;
            let right_attached = state.r_con_state == ConnectedState::Attached;

            if state.left_accel_x != old_state.left_accel_x
                || state.left_accel_y != old_state.left_accel_y
                || state.left_accel_z != old_state.left_accel_z
            {
                let value = Self::get_accel_corrected(Self::get_accel_raw(&state, false));
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::Axis(AxisEvent::LeftAccel(value)),
                );
            }

            if state.right_accel_x != old_state.right_accel_x
                || state.right_accel_y != old_state.right_accel_y
                || state.right_accel_z != old_state.right_accel_z
            {
                let value = Self::get_accel_corrected(Self::get_accel_raw(&state, true));
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::Axis(AxisEvent::RightAccel(value)),
                );
            }

            if state.left_accel_x != old_state.left_accel_x
                || state.left_accel_y != old_state.left_accel_y
                || state.left_accel_z != old_state.left_accel_z
                || state.right_accel_x != old_state.right_accel_x
                || state.right_accel_y != old_state.right_accel_y
                || state.right_accel_z != old_state.right_accel_z
            {
                let mut handles = Vec::new();
                if left_attached {
                    handles.push(Self::get_accel_raw(&state, false));
                }
                if right_attached {
                    handles.push(Self::get_accel_raw(&state, true));
                }

                if let Some(axes) = Self::average_attached(&handles) {
                    let value = Self::get_accel_corrected(axes);
                    Self::emit_filtered(
                        filtered_events,
                        &mut events,
                        Event::Axis(AxisEvent::MultiAccel(value)),
                    );
                }
            }

            if state.left_gyro_x != old_state.left_gyro_x
                || state.left_gyro_y != old_state.left_gyro_y
                || state.left_gyro_z != old_state.left_gyro_z
            {
                let value = Self::get_gyro_corrected(Self::get_gyro_raw(gen, &state, false));
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::Axis(AxisEvent::LeftGyro(value)),
                );
            }

            if state.right_gyro_x != old_state.right_gyro_x
                || state.right_gyro_y != old_state.right_gyro_y
                || state.right_gyro_z != old_state.right_gyro_z
            {
                let value = Self::get_gyro_corrected(Self::get_gyro_raw(gen, &state, true));
                Self::emit_filtered(
                    filtered_events,
                    &mut events,
                    Event::Axis(AxisEvent::RightGyro(value)),
                );
            }

            if state.left_gyro_x != old_state.left_gyro_x
                || state.left_gyro_y != old_state.left_gyro_y
                || state.left_gyro_z != old_state.left_gyro_z
                || state.right_gyro_x != old_state.right_gyro_x
                || state.right_gyro_y != old_state.right_gyro_y
                || state.right_gyro_z != old_state.right_gyro_z
            {
                let mut handles = Vec::new();
                if left_attached {
                    handles.push(Self::get_gyro_raw(gen, &state, false));
                }
                if right_attached {
                    handles.push(Self::get_gyro_raw(gen, &state, true));
                }

                if let Some(axes) = Self::average_attached(&handles) {
                    let value = Self::get_gyro_corrected(axes);
                    Self::emit_filtered(
                        filtered_events,
                        &mut events,
                        Event::Axis(AxisEvent::MultiGyro(value)),
                    );
                }
            }
        }
        events
    }
}

#[cfg(test)]
mod imu_tests {
    use super::*;

    #[test]
    fn go2_left_right_and_center_imu_signs() {
        let old = XInputDataReport::unpack(&[0; XINPUT_PACKET_SIZE]).unwrap();
        let mut state = old;
        state.l_con_state = ConnectedState::Attached;
        state.r_con_state = ConnectedState::Attached;
        state.left_accel_x = 100;
        state.left_accel_y = 200;
        state.left_accel_z = 300;
        state.right_accel_x = 400;
        state.right_accel_y = 500;
        state.right_accel_z = 600;
        state.left_gyro_x = 10;
        state.left_gyro_y = 20;
        state.left_gyro_z = 30;
        state.right_gyro_x = 40;
        state.right_gyro_y = 50;
        state.right_gyro_z = 60;
        let events = Driver::translate_xinput_state(Some(state), Some(old), &[], LegionGoGen::Gen2);
        let vectors: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Axis(axis) => {
                    let (name, vector) = match axis {
                        AxisEvent::LeftAccel(v) => ("left_accel", v),
                        AxisEvent::RightAccel(v) => ("right_accel", v),
                        AxisEvent::MultiAccel(v) => ("center_accel", v),
                        AxisEvent::LeftGyro(v) => ("left_gyro", v),
                        AxisEvent::RightGyro(v) => ("right_gyro", v),
                        AxisEvent::MultiGyro(v) => ("center_gyro", v),
                        _ => return None,
                    };
                    Some((name, vector.pitch, vector.roll, vector.yaw))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            vectors,
            vec![
                ("left_accel", -100, 300, -200),
                ("right_accel", -400, -600, -500),
                ("center_accel", -250, -150, -350),
                ("left_gyro", -10, -30, -20),
                ("right_gyro", -40, -60, -50),
                ("center_gyro", -25, -45, -35),
            ]
        );
        let filter = events.clone();
        assert!(
            Driver::translate_xinput_state(Some(state), Some(old), &filter, LegionGoGen::Gen2)
                .is_empty()
        );
    }

    #[test]
    fn shared_go_driver_keeps_generation_specific_left_gyro_yaw() {
        let old = XInputDataReport::unpack(&[0; XINPUT_PACKET_SIZE]).unwrap();
        let mut state = old;
        state.l_con_state = ConnectedState::Attached;
        state.r_con_state = ConnectedState::Attached;
        state.left_gyro_z = 30;
        state.right_gyro_z = 60;
        for (gen, expected) in [
            (LegionGoGen::Gen1, [30, -60, -15]),
            (LegionGoGen::Gen2, [-30, -60, -45]),
        ] {
            let events = Driver::translate_xinput_state(Some(state), Some(old), &[], gen);
            let yaws: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    Event::Axis(
                        AxisEvent::LeftGyro(v) | AxisEvent::RightGyro(v) | AxisEvent::MultiGyro(v),
                    ) => Some(v.roll),
                    _ => None,
                })
                .collect();
            assert_eq!(yaws, expected);
        }
    }
}
