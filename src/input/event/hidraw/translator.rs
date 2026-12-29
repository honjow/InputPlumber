use std::collections::HashMap;

use thiserror::Error;

use crate::{
    config::capability_map::{
        hidraw::{Endianness, HidrawConfig, ValueType},
        CapabilityMapConfigV2,
    },
    input::{
        capability::Capability,
        event::{
            native::NativeEvent,
            value::{normalize_signed_value, normalize_unsigned_value, InputValue},
        },
    },
};

#[derive(Error, Debug, Clone)]
pub enum DecodeError {
    #[error("Read zero bytes from input report")]
    EmptyInputReport,
    #[error("Input report id {0} does not match expected report id: {1}")]
    UnexpectedReportId(u8, u8),
    #[error("Tried to read byte {0} from input report, but report is only {1} bytes")]
    StartByteExceedsReportSize(usize, usize),
    #[error("Tried to read a {0} sized value from byte {1} in input report, but report is only {2} bytes")]
    ValueExceedsReportSize(usize, usize, usize),
}

/// Used to translate hidraw input reports into native inputplumber events using a
/// capability map.
#[derive(Debug)]
pub struct HidrawEventTranslator {
    mappings: Vec<(Capability, HidrawConfig)>,
    last_state: HashMap<u8, Vec<u8>>,
    legacy_state: Vec<bool>,
}

impl HidrawEventTranslator {
    pub fn new(capability_map: &CapabilityMapConfigV2) -> Self {
        // Build a list of hidraw mappings
        let mut mappings = vec![];
        for mapping in capability_map.mapping.iter() {
            for source_event in mapping.source_events.iter() {
                let Some(hidraw_mapping) = source_event.hidraw.as_ref() else {
                    continue;
                };
                if hidraw_mapping.bit_offset.is_some()
                    && !matches!(hidraw_mapping.value_type, ValueType::Bool)
                {
                    log::warn!(
                        "bit_offset only applies to bool value types, but mapping '{}' uses value_type {:?}",
                        mapping.name,
                        hidraw_mapping.value_type
                    );
                }
                if hidraw_mapping
                    .input_type
                    .as_deref()
                    .is_some_and(|kind| kind != "button")
                    || hidraw_mapping.bit_offset.is_some_and(|bit| bit > 7)
                {
                    continue;
                }
                let capability: Capability = mapping.target_event.clone().into();
                if capability == Capability::NotImplemented {
                    continue;
                }
                mappings.push((capability, hidraw_mapping.clone()));
            }
        }

        let legacy_state = vec![false; mappings.len()];
        Self {
            mappings,
            legacy_state,
            last_state: HashMap::new(),
        }
    }

    pub fn has_hid_translation(&self) -> bool {
        !self.mappings.is_empty()
    }

    pub fn capabilities(&self) -> Vec<Capability> {
        self.mappings.iter().map(|(cap, _)| cap.clone()).collect()
    }

    /// Translates hidraw input reports into native inputplumber events.
    pub fn translate(&mut self, report: &[u8]) -> Vec<NativeEvent> {
        // Key the last state by report id (the first byte of the report; reports
        // with no report id map to 0) so that devices emitting multiple report
        // types never compare values across different report layouts.
        let report_id = report.first().copied().unwrap_or(0);
        let last_state = self.last_state.get(&report_id).cloned();

        let mut events = vec![];
        for (idx, (target_capability, mapping)) in self.mappings.iter().enumerate() {
            let Ok(value) = Self::decode_value(report, mapping) else {
                continue;
            };
            if mapping.input_type.as_deref() == Some("button") {
                // Legacy maps must emit the first pressed report, retain state on
                // short packets, and ignore other report IDs.
                let InputValue::Bool(pressed) = value else {
                    continue;
                };
                if pressed != self.legacy_state[idx] {
                    self.legacy_state[idx] = pressed;
                    events.push(NativeEvent::new(
                        target_capability.clone(),
                        InputValue::Bool(pressed),
                    ));
                }
                continue;
            }
            let Some(ref last_state) = last_state else {
                continue;
            };
            let Ok(last_value) = Self::decode_value(last_state, mapping) else {
                continue;
            };
            if value != last_value {
                events.push(NativeEvent::new(target_capability.clone(), value));
            }
        }

        // Keep a copy of the last state per report id to determine if an
        // event needs to be emitted.
        self.last_state.insert(report_id, report.to_vec());

        events
    }

    /// Return the decoded value for the given input report and mapping
    fn decode_value(report: &[u8], mapping: &HidrawConfig) -> Result<InputValue, DecodeError> {
        // Check if the input report id matches
        if let Some(expected_report_id) = mapping.report_id {
            let Some(report_id) = report.first() else {
                return Err(DecodeError::EmptyInputReport);
            };
            if *report_id != expected_report_id {
                return Err(DecodeError::UnexpectedReportId(
                    *report_id,
                    expected_report_id,
                ));
            }
        }

        // Ensure that the input report is in range of the value
        if mapping.byte_start >= report.len() {
            return Err(DecodeError::StartByteExceedsReportSize(
                mapping.byte_start,
                report.len(),
            ));
        }

        if mapping.input_type.as_deref() == Some("button") {
            let byte = report[mapping.byte_start];
            let pressed = if let Some(expected) = mapping.value {
                byte == expected
            } else if let Some(bit) = mapping.bit_offset {
                bit < 8 && (byte & (1 << bit)) != 0
            } else {
                byte != 0
            };
            return Ok(InputValue::Bool(pressed));
        }
        // Translate the event based on the value type
        match &mapping.value_type {
            ValueType::Bool => {
                let value = Self::decode_bool(report, mapping);
                Ok(InputValue::Bool(value))
            }
            value_type => Self::decode_typed(report, value_type, mapping),
        }
    }

    /// Decode a value according to the given integer value type.
    fn decode_typed(
        report: &[u8],
        value_type: &ValueType,
        mapping: &HidrawConfig,
    ) -> Result<InputValue, DecodeError> {
        let value = Self::decode_int(
            report,
            value_type,
            mapping.byte_start,
            mapping.min_value,
            mapping.max_value,
            mapping.endian.as_ref(),
        )?;
        Ok(match value_type {
            ValueType::UInt8
            | ValueType::Int8
            | ValueType::UInt16
            | ValueType::Int16
            | ValueType::UInt32
            | ValueType::Int32 => InputValue::Float(value[0]),
            ValueType::UInt8Vector2
            | ValueType::UInt16Vector2
            | ValueType::UInt32Vector2
            | ValueType::Int8Vector2
            | ValueType::Int16Vector2
            | ValueType::Int32Vector2 => InputValue::Vector2 {
                x: Some(value[0]),
                y: Some(value[1]),
            },
            ValueType::UInt8Vector3
            | ValueType::UInt16Vector3
            | ValueType::UInt32Vector3
            | ValueType::Int8Vector3
            | ValueType::Int16Vector3
            | ValueType::Int32Vector3 => InputValue::Vector3 {
                x: Some(value[0]),
                y: Some(value[1]),
                z: Some(value[2]),
            },
            ValueType::Bool => unreachable!("bool values are decoded by [decode_bool]"),
        })
    }

    /// Decode the integer(s) for the given value type, returning normalized
    /// values (one per axis for vector types).
    fn decode_int(
        report: &[u8],
        value_type: &ValueType,
        byte_start: usize,
        min_value: Option<i64>,
        max_value: Option<i64>,
        endian: Option<&Endianness>,
    ) -> Result<Vec<f64>, DecodeError> {
        let is_signed = value_type.is_signed();
        let component_size = value_type.component_size();
        let dimensions = value_type.dimensions();

        // Ensure the value(s) don't exceed the report size
        if byte_start + component_size * dimensions > report.len() {
            return Err(DecodeError::ValueExceedsReportSize(
                component_size * dimensions,
                byte_start,
                report.len(),
            ));
        }

        let mut values = vec![0.0; dimensions];
        for (i, value) in values.iter_mut().enumerate() {
            let start = byte_start + i * component_size;
            let raw_value = match component_size {
                1 => {
                    let byte_value = report[start];
                    if is_signed {
                        byte_value.cast_signed() as i64
                    } else {
                        byte_value as i64
                    }
                }
                2 => {
                    let bytes: [u8; 2] = report[start..start + 2].try_into().unwrap();
                    if is_signed {
                        match endian {
                            Some(Endianness::Msb) => i16::from_be_bytes(bytes) as i64,
                            _ => i16::from_le_bytes(bytes) as i64,
                        }
                    } else {
                        match endian {
                            Some(Endianness::Msb) => u16::from_be_bytes(bytes) as i64,
                            _ => u16::from_le_bytes(bytes) as i64,
                        }
                    }
                }
                4 => {
                    let bytes: [u8; 4] = report[start..start + 4].try_into().unwrap();
                    if is_signed {
                        match endian {
                            Some(Endianness::Msb) => i32::from_be_bytes(bytes) as i64,
                            _ => i32::from_le_bytes(bytes) as i64,
                        }
                    } else {
                        match endian {
                            Some(Endianness::Msb) => u32::from_be_bytes(bytes) as i64,
                            _ => u32::from_le_bytes(bytes) as i64,
                        }
                    }
                }
                _ => unreachable!(),
            };

            // Normalize the value
            let (min, max) = if is_signed {
                match component_size {
                    1 => (
                        min_value.unwrap_or(i8::MIN as i64) as f64,
                        max_value.unwrap_or(i8::MAX as i64) as f64,
                    ),
                    2 => (
                        min_value.unwrap_or(i16::MIN as i64) as f64,
                        max_value.unwrap_or(i16::MAX as i64) as f64,
                    ),
                    _ => (
                        min_value.unwrap_or(i32::MIN as i64) as f64,
                        max_value.unwrap_or(i32::MAX as i64) as f64,
                    ),
                }
            } else {
                match component_size {
                    1 => (0.0, max_value.unwrap_or(u8::MAX as i64) as f64),
                    2 => (0.0, max_value.unwrap_or(u16::MAX as i64) as f64),
                    _ => (0.0, max_value.unwrap_or(u32::MAX as i64) as f64),
                }
            };
            if is_signed {
                *value = normalize_signed_value(raw_value as f64, min, max);
            } else {
                *value = normalize_unsigned_value(raw_value as f64, max);
            }
        }

        Ok(values)
    }

    fn decode_bool(report: &[u8], mapping: &HidrawConfig) -> bool {
        let byte_value = report[mapping.byte_start];
        if let Some(bit_offset) = mapping.bit_offset {
            (byte_value & (1 << bit_offset)) != 0
        } else {
            byte_value != 0
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::capability::{Gamepad, GamepadButton};

    fn map(yaml: &str) -> HidrawEventTranslator {
        HidrawEventTranslator::new(&serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn win5_raw_report_replay_press_repeat_release() {
        let mut translator = map(include_str!(
            "../../../../rootfs/usr/share/inputplumber/capability_maps/gpd_v2_hid1.yaml"
        ));
        let idle = [1, 0xa5, 0, 0x5a, 0xff, 0, 1, 9, 0, 0, 0, 0];
        assert!(translator.translate(&idle).is_empty());
        let mut pressed = idle;
        pressed[8..11].copy_from_slice(&[0x68, 0x69, 0x6a]);
        let events = translator.translate(&pressed);
        assert_eq!(events.len(), 3);
        for (event, button) in events.iter().zip([
            GamepadButton::QuickAccess,
            GamepadButton::LeftPaddle1,
            GamepadButton::RightPaddle1,
        ]) {
            assert_eq!(
                event.as_capability(),
                Capability::Gamepad(Gamepad::Button(button))
            );
            assert!(event.pressed());
        }
        assert!(translator.translate(&pressed).is_empty());
        let releases = translator.translate(&idle);
        assert_eq!(releases.len(), 3);
        assert!(releases.iter().all(|event| !event.pressed()));
        assert!(translator.translate(&idle).is_empty());
    }

    #[test]
    fn first_pressed_report_and_short_packets() {
        let mut translator = map(include_str!(
            "../../../../rootfs/usr/share/inputplumber/capability_maps/tf_hid1.yaml"
        ));
        assert!(translator.translate(&[]).is_empty());
        assert!(translator.translate(&[0; 9]).is_empty());
        let mut report = [0; 10];
        report[9] = 1;
        assert!(translator.translate(&report)[0].pressed());
        assert!(translator.translate(&[0; 9]).is_empty());
        report[9] = 0;
        assert!(!translator.translate(&report)[0].pressed());
    }

    #[test]
    fn report_id_bit_and_value_filters() {
        let mut translator = map("version: 2\nkind: CapabilityMap\nname: test\nid: test\nmapping:\n  - name: bit\n    source_events:\n      - hidraw: {input_type: button, report_id: 7, byte_start: 1, bit_offset: 7}\n    target_event: {gamepad: {button: QuickAccess}}\n  - name: value\n    source_events:\n      - hidraw: {input_type: button, report_id: 7, byte_start: 2, value: 105}\n    target_event: {gamepad: {button: LeftPaddle1}}\n");
        assert!(translator.translate(&[6, 0x80, 105]).is_empty());
        assert_eq!(translator.translate(&[7, 0x80, 105]).len(), 2);
        assert!(translator.translate(&[6, 0, 0]).is_empty());
        let released = translator.translate(&[7, 0x01, 104]);
        assert_eq!(released.len(), 2);
        assert!(released.iter().all(|event| !event.pressed()));
    }

    #[test]
    fn invalid_bit_offset_is_rejected_without_panicking() {
        let mut translator = map("version: 2\nkind: CapabilityMap\nname: invalid\nid: invalid\nmapping:\n  - name: invalid\n    source_events:\n      - hidraw: {input_type: button, byte_start: 0, bit_offset: 8}\n    target_event: {gamepad: {button: QuickAccess}}\n");
        assert!(!translator.has_hid_translation());
        assert!(translator.translate(&[0xff]).is_empty());
    }
}
