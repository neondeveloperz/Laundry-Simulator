// Path: src-tauri/src/modbus/mod.rs
// Modbus RTU server thread, CRC helpers, frame encoding/decoding,
// and Tauri commands for managing the server lifecycle.

pub mod client;

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, State};

use crate::state::{AppState, safe_lock};
use crate::types::{
    FaultConfig, LogEntry, Machine, MachineState, MachineType, ModbusFrame, PortMachineFilter,
    RegisterMapping, SimulatorConfig, TrafficLog,
};

// ============================================================
// CRC-16 (Modbus RTU)
// ============================================================

pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &byte in data {
        crc ^= byte as u16;
        for _ in 0..8 {
            if crc & 0x0001 != 0 {
                crc >>= 1;
                crc ^= 0xA001;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

// ============================================================
// ============================================================
// REGISTER & COIL HELPERS
// ============================================================

fn get_coil_value(bit_addr: u16, m: &Machine) -> bool {
    // Both 1-based and 0-based wire address support (e.g. LB16 is 16 or 15)
    if m.machine_type == MachineType::Washer {
        match bit_addr {
            // LB2: Door closed ok
            1 | 2 => m.door_status != 1,
            // LB110: real KH18070HSE reports it inverted from the manual — 1 = door open
            109 | 110 => m.door_status == 1,
            // LB16: Door switch (0=Open, 1=Closed)
            15 | 16 => m.door_status != 1,
            // LB112: Door bolt lock (1=Locked)
            111 | 112 => m.door_status == 3,
            // LB50: Running state (0=Standby, 1=Running)
            49 | 50 => !matches!(m.state, MachineState::Idle | MachineState::Completed),
            // LB51: Pause (0)
            51 => false,
            // LB52: Error Flag
            52 | 53 => m.error_code > 0,
            // LB138: Water fill timeout
            137 | 138 => m.error_code == 2,
            // LB140: Drainage timeout
            139 | 140 => m.error_code == 3,
            // LB141: Over-temperature
            141 | 142 => m.error_code == 1,
            // LB136: Door fault
            135 | 136 => m.error_code == 4,
            _ => false,
        }
    } else {
        // Dryer KH28050HSA
        match bit_addr {
            // LB3: Door Switch (1=Closed, 0=Open)
            2 | 3 => m.door_status != 1,
            // LB17: Main Status (1=Stop/Idle, 2=Running)
            16 | 17 => !matches!(m.state, MachineState::Idle | MachineState::Completed),
            // LB18: Main Alarm Flag (0=Normal, 1=Alarm)
            18 | 19 => m.error_code > 0,
            // LB33..LB47 (1-based LB numbers; fc01_response shifts 0-based start=32 by +1)
            33 => m.error_code == 33, // Communication station not connected
            34 => m.error_code == 13 || m.error_code == 34, // Emergency stop
            35 => m.error_code == 2 || m.error_code == 35, // Motor overload
            36 => m.error_code == 3 || m.error_code == 36, // Over-temperature
            37 => m.error_code == 1 || m.error_code == 37, // Air outlet over-temperature
            42 => m.error_code == 4 || m.error_code == 42, // Flame failure
            38..=47 => m.error_code == bit_addr as u32,
            _ => false,
        }
    }
}

fn fc01_response(unit_id: u8, start: u16, count: u16, m: &Machine) -> Option<Vec<u8>> {
    if count == 0 || count > 2000 {
        return None;
    }
    let byte_count = ((count + 7) / 8) as usize;
    let mut resp = vec![unit_id, 0x01, byte_count as u8];
    let mut bytes = vec![0u8; byte_count];
    // If master requested 32 (0-based for LB33), shift +1 to 1-based LB33..LB47
    let shift = if start == 32 { 1 } else { 0 };
    for i in 0..count {
        let bit_addr = start.saturating_add(i).saturating_add(shift);
        if get_coil_value(bit_addr, m) {
            bytes[(i / 8) as usize] |= 1 << (i % 8);
        }
    }
    resp.extend_from_slice(&bytes);
    let crc = crc16(&resp);
    resp.push((crc & 0xFF) as u8);
    resp.push((crc >> 8) as u8);
    Some(resp)
}

/// Factory coin pulse value in THB (Dryer param 61 / Richimo standard: 1 coin = 10 THB).
/// `Machine.coins` and `Machine.total_coins` are stored in THB for the UI, while Modbus
/// registers (`4X306`, `5X814`, `5X834`, `5X835`, `5X836`) carry coin counts per the manuals.
const COIN_VALUE_THB: u32 = 10;

fn thb_to_coins_u16(thb: u32) -> u16 {
    (thb / COIN_VALUE_THB).min(u16::MAX as u32) as u16
}

fn get_register_value(addr: u16, m: &Machine, map: &RegisterMapping, cfg: &SimulatorConfig) -> u16 {
    if m.machine_type == crate::types::MachineType::Dryer {
        // Dryer custom mapping (KH28050HSA / Standard)
        // 801: Current Temp (°C)
        if addr == 801 || addr == map.temperature {
            m.temperature as u16
        }
        // 802: Elapsed Time (min)
        else if addr == 802 {
            let total = crate::programs::get_program_duration(m.machine_type, m.program, cfg);
            let elapsed = if m.time_remaining > 0 { total.saturating_sub(m.time_remaining) } else { 0 };
            (elapsed / 60) as u16
        }
        // 803: Elapsed Time (s)
        else if addr == 803 {
            let total = crate::programs::get_program_duration(m.machine_type, m.program, cfg);
            let elapsed = if m.time_remaining > 0 { total.saturating_sub(m.time_remaining) } else { 0 };
            (elapsed % 60) as u16
        }
        // 804: Machine State & Door (KH28050HSA: 0=Door Open, 1=Standby/Idle, 2=Drying, 3=Cool Down, 4=Finish)
        else if addr == 804 || addr == map.state || addr == map.door_status {
            if m.door_status == 1 {
                0 // Door open
            } else if m.state == crate::types::MachineState::Idle {
                1 // Idle / Standby
            } else if m.state == crate::types::MachineState::Completed {
                4 // Finish (cycle completed, awaiting return to idle)
            } else {
                let (step_idx, _, _) = crate::programs::get_active_step_details(m.machine_type, m.program, m.time_remaining, cfg);
                if step_idx >= 1 { 3 } else { 2 } // 2 = Drying, 3 = Cool Down
            }
        }
        // 805: Target / Set Temperature (°C)
        else if addr == 805 {
            let (_, step, _) = crate::programs::get_active_step_details(m.machine_type, m.program, m.time_remaining, cfg);
            if m.time_remaining > 0 { step.target_temp as u16 } else { m.set_temp as u16 }
        }
        // 806: Remaining Minutes
        else if addr == 806 || addr == map.time_min {
            (m.time_remaining / 60) as u16
        }
        // 807: Remaining Seconds
        else if addr == 807 || addr == map.time_sec {
            (m.time_remaining % 60) as u16
        }
        // 809 / 307: Selected Program (1, 2, 3) — edge-runtime reads r[8] (reg 809)
        else if addr == 809 || addr == 307 || addr == map.program {
            m.program as u16
        }
        // 811: Outlet (Exhaust) Temperature (°C)
        else if addr == 811 {
            m.temperature as u16
        }
        // 813: Total Hours
        else if addr == 813 || addr == map.time_min + 2 {
            (m.time_remaining / 3600) as u16
        }
        // 814: Total Minutes
        else if addr == 814 {
            ((m.time_remaining % 3600) / 60) as u16
        }
        // 817: Inlet Temperature (°C)
        else if addr == 817 {
            let (_, step, _) = crate::programs::get_active_step_details(m.machine_type, m.program, m.time_remaining, cfg);
            if m.time_remaining > 0 { step.target_temp as u16 } else { 75 }
        }
        // 834: Current Cycle Coins (in coin count per KH28050HSA manual)
        else if addr == 834 || addr == map.coins {
            thb_to_coins_u16(m.coins)
        }
        // 835: Coins in Box (in coin count per KH28050HSA manual)
        else if addr == 835 {
            thb_to_coins_u16(m.total_coins)
        }
        // 836: Total Coins Lifetime (in coin count per KH28050HSA manual)
        else if addr == 836 || addr == map.total_coins {
            thb_to_coins_u16(m.total_coins)
        }
        // 128: Motor RPM
        else if addr == 128 || addr == map.rpm {
            m.rpm as u16
        }
        // Machine ID / Error
        else if addr == map.machine_id {
            m.unit_id as u16
        } else if addr == map.error_code || addr == 33 {
            m.error_code as u16
        } else if addr == map.error_flag || addr == 18 {
            if m.error_code > 0 { 2 } else { 1 } // LB18: 1=Normal, 2=Alarm
        } else {
            0
        }
    } else {
        // Washer standard mapping (KH18070HSE / Standard)
        // 801: Water Level (cm)
        if addr == 801 || addr == map.water_level {
            m.water_level as u16
        }
        // 802: Current Temperature (°C, 1:1)
        else if addr == 802 || addr == map.temperature {
            m.temperature as u16
        }
        // 803: Step Remaining Minutes
        else if addr == 803 || addr == map.time_min {
            let (_, _, step_remain) = crate::programs::get_active_step_details(m.machine_type, m.program, m.time_remaining, cfg);
            (step_remain / 60) as u16
        }
        // 804: Step Remaining Seconds
        else if addr == 804 || addr == map.time_sec {
            let (_, _, step_remain) = crate::programs::get_active_step_details(m.machine_type, m.program, m.time_remaining, cfg);
            (step_remain % 60) as u16
        }
        // 805: Error / Prompt Code (0=normal, 1-156; 136=Door open/abnormal per KH18070HSE)
        else if addr == 805 || addr == map.error_code {
            if m.error_code > 0 {
                m.error_code as u16
            } else if m.door_status == 1 {
                136
            } else {
                0
            }
        }
        // 806: Water level setting step (0=none, 1=low, 2=medium, 3=high)
        else if addr == 806 {
            let (_, step, _) = crate::programs::get_active_step_details(m.machine_type, m.program, m.time_remaining, cfg);
            if m.time_remaining == 0 || step.target_water == 0 {
                0
            } else if step.target_water <= 20 {
                1
            } else if step.target_water <= 40 {
                2
            } else {
                3
            }
        }
        // 807: Water level setpoint (cm)
        else if addr == 807 {
            let (_, step, _) = crate::programs::get_active_step_details(m.machine_type, m.program, m.time_remaining, cfg);
            if m.time_remaining > 0 { step.target_water } else { 0 }
        }
        // 808: Temperature setpoint (°C)
        else if addr == 808 {
            let (_, step, _) = crate::programs::get_active_step_details(m.machine_type, m.program, m.time_remaining, cfg);
            if m.time_remaining > 0 { step.target_temp } else { m.set_temp as u16 }
        }
        // 809: Running speed setpoint (RPM)
        else if addr == 809 {
            let (_, step, _) = crate::programs::get_active_step_details(m.machine_type, m.program, m.time_remaining, cfg);
            if m.time_remaining > 0 { step.target_rpm } else { m.set_rpm as u16 }
        }
        // 811: Automatic program remaining time (min)
        else if addr == 811 {
            (m.time_remaining / 60) as u16
        }
        // 812: Automatic program remaining time (s)
        else if addr == 812 {
            (m.time_remaining % 60) as u16
        }
        // 813: Drum RPM
        else if addr == 813 || addr == map.rpm {
            m.rpm as u16
        }
        // 814: Total Coins Lifetime (in coin count per KH18070HSE manual)
        else if addr == 814 || addr == map.total_coins {
            thb_to_coins_u16(m.total_coins)
        }
        // 818: Selected Program (1-30)
        else if addr == 818 || addr == map.program {
            m.program as u16
        }
        // 819: Current Step (1=fill, 2=wash, 3=rinse, 4=spin)
        else if addr == 819 || addr == map.state {
            let (step_idx, _, _) = crate::programs::get_active_step_details(m.machine_type, m.program, m.time_remaining, cfg);
            if m.time_remaining > 0 { (step_idx + 1) as u16 } else { 0 }
        }
        // 833: Total hours
        else if addr == 833 || addr == map.time_min + 2 {
            (m.time_remaining / 3600) as u16
        }
        // 834: Total minutes
        else if addr == 834 {
            ((m.time_remaining % 3600) / 60) as u16
        }
        // 835: Current cycle coins (in coin count per KH18070HSE manual)
        else if addr == 835 || addr == map.coins {
            thb_to_coins_u16(m.coins)
        }
        // 836: Coin box count (in coin count per KH18070HSE manual)
        else if addr == 836 {
            thb_to_coins_u16(m.total_coins)
        }
        // Fallback / legacy support:
        else if addr == map.door_status {
            m.door_status as u16
        } else if addr == map.error_flag {
            if m.error_code > 0 { 1 } else { 0 }
        } else if addr == map.machine_id {
            m.unit_id as u16
        } else {
            0
        }
    }
}

fn emit_modbus_log(handle: &AppHandle, msg: String) {
    let _ = handle.emit("log-event", &LogEntry {
        timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
        level: "MODBUS".into(),
        message: msg,
    });
}

/// Pure state-transition handler for Modbus register writes (FC06 / FC16).
/// Uses 0-based PDU addresses per KH18070HSE / KH28050HSA manuals (`Reg - 1`):
///   300 (`4X301`) = Reset alarm / mute buzzer
///   301 (`4X302`) = Restore CUMA inverter defaults (Washer only; no-op in simulator)
///   302 (`4X303`) = Remote start
///   303 (`4X304`) = Remote next step (Dryer also uses this to advance to cool-down / finish)
///   304 (`4X305`) = Remote stop (Washer only; Dryer has no `4X305`)
///   305 (`4X306`) = Remote payment (number of coins inserted; 1 coin = COIN_VALUE_THB)
///   306 (`4X307`) = Select program number
fn apply_write_core(
    addr: u16,
    value: u16,
    m: &mut Machine,
    cfg: &SimulatorConfig,
    map: &RegisterMapping,
) -> Option<String> {
    use crate::programs::{get_program_duration, get_program_price};
    use crate::types::{MachineState, MachineType};

    let clean_addr = if addr >= 40000 {
        addr.saturating_sub(40000)
    } else if addr >= 30000 {
        addr.saturating_sub(30000)
    } else {
        addr
    };

    let pdu = |reg: u16| reg.saturating_sub(1);
    let reset_pdu = pdu(map.write_error_reset);
    let start_pdu = pdu(map.write_start);
    let advance_pdu = pdu(map.write_advance);
    let stop_pdu = pdu(map.write_stop);
    let coins_pdu = pdu(map.write_coins);
    let prog_pdu = pdu(map.write_program);

    if clean_addr == reset_pdu {
        if value == 1 {
            m.state = MachineState::Idle;
            m.error_code = 0;
            m.temperature = 25.0;
            m.door_status = 2;
            return Some(format!("Modbus: Error reset on machine #{}", m.id));
        }
        return None;
    }

    if clean_addr == start_pdu {
        if value == 1 && (m.state == MachineState::Idle || m.state == MachineState::Completed) {
            let price = get_program_price(m.machine_type, m.program, cfg);
            if m.coins >= price && m.door_status != 1 {
                let mut duration = get_program_duration(m.machine_type, m.program, cfg);
                let extra_coins = m.coins - price;
                if m.machine_type == MachineType::Dryer && extra_coins > 0 {
                    // Dryer top-up: 10 THB = +5 minutes (300 seconds)
                    let extra_seconds = (extra_coins / COIN_VALUE_THB) * 300;
                    duration += extra_seconds;
                    m.total_coins = m.total_coins.saturating_add(extra_coins);
                    m.coins = 0;
                } else {
                    m.coins -= price;
                }

                m.total_coins = m.total_coins.saturating_add(price);
                m.time_remaining = duration;
                m.door_status = 3;
                if m.machine_type == MachineType::Washer {
                    m.state = MachineState::Filling;
                    m.water_level = 30;
                } else {
                    m.state = MachineState::Drying;
                    m.temperature = 45.0;
                }
                return Some(format!(
                    "Modbus: Machine #{} STARTED (prog={}, price={}, extra_time={}s, total_time={}s)",
                    m.id,
                    m.program,
                    price,
                    if m.machine_type == MachineType::Dryer {
                        (extra_coins / COIN_VALUE_THB) * 300
                    } else {
                        0
                    },
                    duration
                ));
            } else {
                let reason = if m.coins < price {
                    format!("insufficient coins ({}฿ < {}฿ required)", m.coins, price)
                } else {
                    "door is open".to_string()
                };
                return Some(format!("Modbus: Machine #{} START REJECTED — {}", m.id, reason));
            }
        } else if value == 1 {
            return Some(format!(
                "Modbus: Machine #{} START REJECTED — state is {:?} (must be Idle or Completed)",
                m.id, m.state
            ));
        }
        return None;
    }

    if m.machine_type == MachineType::Dryer && (clean_addr == stop_pdu || clean_addr == advance_pdu) {
        if value == 1 {
            // Dryer 4X304 (PDU 303): drying -> cool-down -> finish -> return to idle
            if let Some((old, new)) = crate::commands::machine::advance_machine_step(m, cfg) {
                return Some(format!(
                    "Modbus: Dryer #{} advance {} → {} (remain={}s)",
                    m.id, old, new, m.time_remaining
                ));
            }
        }
        return None;
    }

    if m.machine_type == MachineType::Washer && clean_addr == advance_pdu {
        if value == 1 {
            // Washer 4X304 (PDU 303): Filling -> Washing -> Rinsing -> Spinning -> Completed -> Idle
            if let Some((old, new)) = crate::commands::machine::advance_machine_step(m, cfg) {
                return Some(format!(
                    "Modbus: Machine #{} advance {} → {} (remain={}s)",
                    m.id, old, new, m.time_remaining
                ));
            }
        }
        return None;
    }

    if m.machine_type == MachineType::Washer && clean_addr == stop_pdu {
        if value == 1 {
            m.state = MachineState::Idle;
            m.door_status = 2;
            m.rpm = 0;
            m.water_level = 0;
            m.temperature = 25.0;
            m.time_remaining = 0;
            return Some(format!("Modbus: Machine #{} STOPPED via write command", m.id));
        }
        return None;
    }

    if clean_addr == coins_pdu {
        if value == 0 {
            return None;
        }
        // Per KH18070HSE / KH28050HSA manuals (4X306, PDU 305): value is number of coins inserted.
        let added_thb = (value as u32).saturating_mul(COIN_VALUE_THB);
        if m.machine_type == MachineType::Dryer && m.state == MachineState::Drying {
            // Mid-cycle top-up while running: 1 coin (10 THB) = +5 minutes (300 seconds)
            let extra_seconds = (value as u32).saturating_mul(300);
            m.time_remaining = m.time_remaining.saturating_add(extra_seconds);
            m.total_coins = m.total_coins.saturating_add(added_thb);
            return Some(format!(
                "Modbus: Dryer #{} top-up +{} coin(s) (+{}฿, +{}s, remain={}s)",
                m.id, value, added_thb, extra_seconds, m.time_remaining
            ));
        } else {
            m.coins = m.coins.saturating_add(added_thb);
            return Some(format!(
                "Modbus: Machine #{} coins +{} coin(s) (+{}฿, total={}฿)",
                m.id, value, added_thb, m.coins
            ));
        }
    }

    if clean_addr == prog_pdu {
        if (1..=30).contains(&value) {
            m.program = value as u8;
            return Some(format!("Modbus: Machine #{} program set to {}", m.id, value));
        }
        return Some(format!(
            "Modbus: Machine #{} ignored out-of-range program {}",
            m.id, value
        ));
    }

    Some(format!(
        "Modbus: Machine #{} — unhandled write reg {} = {} (no matching mapping)",
        m.id, clean_addr, value
    ))
}

fn apply_write_to_machine(
    addr: u16,
    value: u16,
    m: &mut Machine,
    cfg: &SimulatorConfig,
    map: &RegisterMapping,
    handle: &AppHandle,
) {
    if let Some(msg) = apply_write_core(addr, value, m, cfg, map) {
        emit_modbus_log(handle, msg);
    }
    let _ = handle.emit("machines-updated", ());
}

fn apply_coil_write_to_machine(
    addr: u16,
    value: u16,
    m: &mut Machine,
    cfg: &SimulatorConfig,
    map: &RegisterMapping,
    handle: &AppHandle,
) {
    // Standard Modbus coil ON is 0xFF00
    if value == 0xFF00 {
        if addr == 303 || addr == 302 || addr == 1 {
            apply_write_to_machine(map.write_start.saturating_sub(1), 1, m, cfg, map, handle);
        } else if addr == 305 || addr == 304 || addr == 3 {
            apply_write_to_machine(map.write_stop.saturating_sub(1), 1, m, cfg, map, handle);
        } else if addr == 301 || addr == 300 || addr == 0 {
            apply_write_to_machine(map.write_error_reset.saturating_sub(1), 1, m, cfg, map, handle);
        }
    }
}

// ============================================================
// FRAME ENCODE / DECODE
// ============================================================

fn fc03_response_dynamic(
    unit_id: u8,
    start: u16,
    count: u16,
    m: &Machine,
    map: &RegisterMapping,
    cfg: &SimulatorConfig,
) -> Option<Vec<u8>> {
    // Modbus spec: max 125 registers per read request
    if count == 0 || count > 125 {
        return None;
    }
    let base_addr = if start >= 40000 {
        start.saturating_sub(40000)
    } else if start >= 30000 {
        start.saturating_sub(30000)
    } else {
        start
    };

    // If master requested 800 (0-based for 801), shift +1 to map to 801
    let shift = if base_addr == 800 {
        1
    } else if base_addr == 300 {
        1
    } else {
        0
    };

    let mut resp = vec![unit_id, 0x03, (count * 2) as u8];
    for i in 0..count {
        let v = get_register_value(base_addr.saturating_add(i).saturating_add(shift), m, map, cfg);
        resp.push((v >> 8) as u8);
        resp.push((v & 0xFF) as u8);
    }
    let crc = crc16(&resp);
    resp.push((crc & 0xFF) as u8);
    resp.push((crc >> 8) as u8);
    Some(resp)
}

fn write_echo_response(frame: &[u8]) -> Vec<u8> {
    frame.to_vec()
}

fn decode_modbus_pdu(frame: &[u8], port_name: Option<&str>) -> Option<ModbusFrame> {
    if frame.len() < 6 {
        return None;
    }
    let unit_id = frame[0];
    let fc      = frame[1];
    let addr    = u16::from_be_bytes([frame[2], frame[3]]);
    let qty     = u16::from_be_bytes([frame[4], frame[5]]);
    let hex     = frame.iter().map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(" ");
    let desc = match fc {
        0x01 => format!("Read {} coils @ {}", qty, addr),
        0x02 => format!("Read {} inputs @ {}", qty, addr),
        0x03 => format!("Read {} regs @ {}", qty, 40000 + addr),
        0x04 => format!("Read {} input regs @ {}", qty, 30000 + addr),
        0x05 => format!("Write coil {} = 0x{:04X}", addr, qty),
        0x06 => format!("Write reg {} = {}", addr, qty),
        0x10 => format!("Write {} regs @ {}", qty, addr),
        _    => format!("FC{:02X}", fc),
    };
    Some(ModbusFrame {
        port: port_name.map(|s| s.to_string()),
        unit_id,
        function_code: fc,
        address: addr,
        quantity: qty,
        hex,
        desc,
        timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
    })
}

// ============================================================
// SERVER BACKGROUND THREAD
// ============================================================

fn machine_matches_filter(m: &Machine, port_name: &str, filter: &PortMachineFilter) -> bool {
    let port_ok = m.port.is_none() || m.port.as_deref() == Some(port_name);
    if !port_ok {
        return false;
    }
    match filter {
        PortMachineFilter::All => true,
        PortMachineFilter::WashersOnly => m.machine_type == MachineType::Washer,
        PortMachineFilter::DryersOnly => m.machine_type == MachineType::Dryer,
        PortMachineFilter::Custom(ids) => ids.contains(&m.unit_id),
    }
}

fn find_target_machine_idx(
    machines: &[Machine],
    unit_id: u8,
    port_name: &str,
    filter: &PortMachineFilter,
) -> Option<usize> {
    machines
        .iter()
        .position(|m| m.unit_id == unit_id && m.port.as_deref() == Some(port_name) && machine_matches_filter(m, port_name, filter))
        .or_else(|| {
            machines
                .iter()
                .position(|m| m.unit_id == unit_id && m.port.is_none() && machine_matches_filter(m, port_name, filter))
        })
}

fn build_modbus_pdu_response(
    pdu: &[u8],
    port_name: &str,
    machine_filter: &PortMachineFilter,
    machines: &Arc<Mutex<Vec<Machine>>>,
    config: &Arc<Mutex<SimulatorConfig>>,
    fault_cfg: &Arc<Mutex<FaultConfig>>,
    stop_flag: &Arc<AtomicBool>,
    handle: &AppHandle,
) -> Option<(u8, Vec<u8>)> {
    let unit_id = *pdu.first()?;
    let fc = *pdu.get(1)?;
    let addr = u16::from_be_bytes([*pdu.get(2)?, *pdu.get(3)?]);
    let qty = u16::from_be_bytes([*pdu.get(4)?, *pdu.get(5)?]);

    let is_machine_allowed = {
        let m_lock = safe_lock(machines);
        m_lock
            .iter()
            .any(|m| m.unit_id == unit_id && machine_matches_filter(m, port_name, machine_filter))
    };

    if !is_machine_allowed {
        return None;
    }

    if let Some(decoded) = decode_modbus_pdu(pdu, Some(port_name)) {
        let _ = handle.emit("modbus-frame", &decoded);
    }

    let fault = safe_lock(fault_cfg).clone();
    if fault.timeout {
        for _ in 0..40 {
            if stop_flag.load(Ordering::SeqCst) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        return None;
    }
    if fault.exception_code > 0 {
        return Some((fc, vec![unit_id, 0x80 | fc, fault.exception_code]));
    }

    let mut m_lock = safe_lock(machines);
    let cfg_lock = safe_lock(config);
    let target_idx = find_target_machine_idx(&m_lock, unit_id, port_name, machine_filter);

    let m = target_idx.map(|idx| &mut m_lock[idx])?;
    let map = match m.machine_type {
        MachineType::Washer => &cfg_lock.washer_mapping,
        MachineType::Dryer => &cfg_lock.dryer_mapping,
    };

    let rtu_with_crc = match fc {
        0x01 | 0x02 => fc01_response(unit_id, addr, qty, m),
        0x03 | 0x04 => fc03_response_dynamic(unit_id, addr, qty, m, map, &cfg_lock),
        0x05 => {
            apply_coil_write_to_machine(addr, qty, m, &cfg_lock, map, handle);
            Some(vec![unit_id, fc, pdu[2], pdu[3], pdu[4], pdu[5], 0, 0])
        }
        0x06 => {
            apply_write_to_machine(addr, qty, m, &cfg_lock, map, handle);
            Some(vec![unit_id, fc, pdu[2], pdu[3], pdu[4], pdu[5], 0, 0])
        }
        0x10 => {
            let byte_count = *pdu.get(6)? as u16;
            if byte_count != qty * 2 {
                None
            } else {
                for i in 0..qty {
                    let idx = 7 + (i as usize) * 2;
                    if idx + 1 < pdu.len() {
                        let val = u16::from_be_bytes([pdu[idx], pdu[idx + 1]]);
                        apply_write_to_machine(addr.saturating_add(i), val, m, &cfg_lock, map, handle);
                    }
                }
                Some(vec![unit_id, fc, pdu[2], pdu[3], pdu[4], pdu[5], 0, 0])
            }
        }
        _ => None,
    }?;

    // Strip trailing 2-byte CRC placeholder/checksum so caller can frame for RTU or TCP
    let pdu_len = rtu_with_crc.len().saturating_sub(2);
    Some((fc, rtu_with_crc[..pdu_len].to_vec()))
}

fn modbus_tcp_server_loop(
    bind_addr:        &str,
    port_name:        &str,
    machine_filter:   &PortMachineFilter,
    stop_flag:        &Arc<AtomicBool>,
    machines:         &Arc<Mutex<Vec<Machine>>>,
    config:           &Arc<Mutex<SimulatorConfig>>,
    fault_cfg:        &Arc<Mutex<FaultConfig>>,
    rx_counter:       &Arc<Mutex<u64>>,
    tx_counter:       &Arc<Mutex<u64>>,
    handle:           &AppHandle,
    modbus_connected: &Arc<AtomicBool>,
) {
    use std::net::TcpListener;

    let listener = match TcpListener::bind(bind_addr) {
        Ok(l) => {
            let _ = l.set_nonblocking(true);
            modbus_connected.store(true, Ordering::SeqCst);
            let _ = handle.emit("log-event", &LogEntry {
                timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
                level: "MODBUS".into(),
                message: format!("Modbus TCP: Server listening on {}", bind_addr),
            });
            l
        }
        Err(e) => {
            let _ = handle.emit("log-event", &LogEntry {
                timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
                level: "ERROR".into(),
                message: format!("Modbus TCP: Failed to bind {}: {}", bind_addr, e),
            });
            return;
        }
    };

    while !stop_flag.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let mf = machine_filter.clone();
                let sf = Arc::clone(stop_flag);
                let ms = Arc::clone(machines);
                let cfg = Arc::clone(config);
                let fc = Arc::clone(fault_cfg);
                let rxc = Arc::clone(rx_counter);
                let txc = Arc::clone(tx_counter);
                let h = handle.clone();
                let pn = port_name.to_string();

                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut mbap = [0u8; 6];
                    while !sf.load(Ordering::SeqCst) {
                        match stream.read_exact(&mut mbap) {
                            Ok(()) => {
                                let tx_id = u16::from_be_bytes([mbap[0], mbap[1]]);
                                let proto_id = u16::from_be_bytes([mbap[2], mbap[3]]);
                                let length = u16::from_be_bytes([mbap[4], mbap[5]]) as usize;
                                if proto_id != 0 || length < 2 || length > 260 {
                                    break;
                                }
                                let mut pdu = vec![0u8; length];
                                if stream.read_exact(&mut pdu).is_err() {
                                    break;
                                }
                                *safe_lock(&rxc) += 1;
                                let rx_hex = pdu.iter().map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(" ");
                                let _ = h.emit("traffic-event", &TrafficLog {
                                    direction: "RX".into(),
                                    hex: rx_hex,
                                    timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
                                    port: Some(pn.clone()),
                                });

                                if let Some((func_code, resp_pdu)) =
                                    build_modbus_pdu_response(&pdu, &pn, &mf, &ms, &cfg, &fc, &sf, &h)
                                {
                                    let len_bytes = (resp_pdu.len() as u16).to_be_bytes();
                                    let mut tcp_resp = Vec::with_capacity(6 + resp_pdu.len());
                                    tcp_resp.extend_from_slice(&tx_id.to_be_bytes());
                                    tcp_resp.extend_from_slice(&[0, 0, len_bytes[0], len_bytes[1]]);
                                    tcp_resp.extend_from_slice(&resp_pdu);

                                    if stream.write_all(&tcp_resp).and_then(|_| stream.flush()).is_err() {
                                        break;
                                    }
                                    *safe_lock(&txc) += 1;
                                    let tx_hex = resp_pdu.iter().map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(" ");
                                    let _ = h.emit("traffic-event", &TrafficLog {
                                        direction: "TX".into(),
                                        hex: tx_hex,
                                        timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
                                        port: Some(pn.clone()),
                                    });
                                    if matches!(func_code, 0x05 | 0x06 | 0x10) {
                                        let _ = h.emit("machines-updated", ());
                                    }
                                }
                            }
                            Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut || e.kind() == std::io::ErrorKind::WouldBlock => {
                                continue;
                            }
                            Err(_) => break,
                        }
                    }
                });
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    modbus_connected.store(false, Ordering::SeqCst);
}

pub fn modbus_server_thread(
    port_name:        String,
    baud:             u32,
    machine_filter:   PortMachineFilter,
    stop_flag:        Arc<AtomicBool>,
    machines:         Arc<Mutex<Vec<Machine>>>,
    config:           Arc<Mutex<SimulatorConfig>>,
    fault_cfg:        Arc<Mutex<FaultConfig>>,
    rx_counter:       Arc<Mutex<u64>>,
    tx_counter:       Arc<Mutex<u64>>,
    handle:           AppHandle,
    modbus_connected: Arc<AtomicBool>,
) {
    if let Some(bind_addr) = port_name.strip_prefix("tcp://") {
        modbus_tcp_server_loop(
            bind_addr,
            &port_name,
            &machine_filter,
            &stop_flag,
            &machines,
            &config,
            &fault_cfg,
            &rx_counter,
            &tx_counter,
            &handle,
            &modbus_connected,
        );
        let _ = handle.emit("log-event", &LogEntry {
            timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
            level: "MODBUS".into(),
            message: format!("Modbus: Server stopped on {}", port_name),
        });
        return;
    }
    'reconnect: loop {
        if stop_flag.load(Ordering::SeqCst) { break; }

        let port_result = serialport::new(&port_name, baud)
            .timeout(Duration::from_millis(10))
            .open();

        let mut port = match port_result {
            Ok(p) => {
                modbus_connected.store(true, Ordering::SeqCst);
                let filter_desc = match &machine_filter {
                    PortMachineFilter::All => "All machines".to_string(),
                    PortMachineFilter::WashersOnly => "Washers only".to_string(),
                    PortMachineFilter::DryersOnly => "Dryers only".to_string(),
                    PortMachineFilter::Custom(ids) => format!("Machines: {:?}", ids),
                };
                let _ = handle.emit("log-event", &LogEntry {
                    timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
                    level: "MODBUS".into(),
                    message: format!("Modbus: Opened {} @ {} baud ({})", port_name, baud, filter_desc),
                });
                p
            }
            Err(e) => {
                modbus_connected.store(false, Ordering::SeqCst);
                let _ = handle.emit("log-event", &LogEntry {
                    timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
                    level: "ERROR".into(),
                    message: format!("Modbus: Failed to open {}: {} — retrying in 3s", port_name, e),
                });
                for _ in 0..30 {
                    if stop_flag.load(Ordering::SeqCst) { break 'reconnect; }
                    std::thread::sleep(Duration::from_millis(100));
                }
                continue 'reconnect;
            }
        };

        let mut buf     = [0u8; 256];
        let mut frame: Vec<u8> = Vec::with_capacity(256);
        let mut last_rx = std::time::Instant::now();

        loop {
            if stop_flag.load(Ordering::SeqCst) { break 'reconnect; }

            // Inter-frame silence detection: if we have accumulated bytes
            // but no new data for >5ms, the frame is complete (or garbage).
            // Modbus RTU standard: 3.5 char silence = frame boundary.
            if !frame.is_empty() && last_rx.elapsed() > Duration::from_millis(5) {
                let expected_len = if frame.len() >= 2 {
                    match frame[1] {
                        0x01 | 0x02 => Some(8usize),
                        0x03 | 0x04 => Some(8usize),
                        0x05        => Some(8usize),
                        0x06        => Some(8usize),
                        0x10 if frame.len() >= 7 => {
                            let byte_count = frame[6] as usize;
                            Some(9 + byte_count)
                        }
                        _ => None,
                    }
                } else {
                    None
                };

                let should_discard = match expected_len {
                    None => true,
                    Some(len) => frame.len() != len,
                };

                if should_discard {
                    let garbage_hex = frame.iter().map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(" ");
                    let _ = handle.emit("log-event", &LogEntry {
                        timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
                        level: "WARN".into(),
                        message: format!("Modbus [{}]: Discarded {} stale bytes: {}", port_name, frame.len(), garbage_hex),
                    });
                    frame.clear();
                }
            }

            match port.read(&mut buf) {
                Ok(n) if n > 0 => {
                    frame.extend_from_slice(&buf[..n]);
                    if frame.len() > 512 {
                        let dropped = frame.len();
                        frame.clear();
                        let _ = handle.emit("log-event", &LogEntry {
                            timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
                            level: "WARN".into(),
                            message: format!("Modbus [{}]: Cleared oversized RX buffer ({} bytes)", port_name, dropped),
                        });
                        continue;
                    }
                    last_rx = std::time::Instant::now();

                    let expected_len = if frame.len() >= 2 {
                        match frame[1] {
                            0x01 | 0x02 => Some(8usize),
                            0x03 | 0x04 => Some(8usize),
                            0x05        => Some(8usize),
                            0x06        => Some(8usize),
                            0x10 if frame.len() >= 7 => {
                                let byte_count = frame[6] as usize;
                                Some(9 + byte_count)
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };

                    if let Some(len) = expected_len {
                        if frame.len() < len { continue; }

                        let raw = frame.drain(..len).collect::<Vec<_>>();

                        // CRC validation
                        let payload_crc = crc16(&raw[..raw.len()-2]);
                        let frame_crc   = u16::from_le_bytes([raw[raw.len()-2], raw[raw.len()-1]]);
                        if payload_crc != frame_crc {
                            let _ = handle.emit("log-event", &LogEntry {
                                timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
                                level: "ERROR".into(),
                                message: format!("Modbus [{}]: CRC error on received frame", port_name),
                            });
                            frame.clear();
                            continue;
                        }

                        *safe_lock(&rx_counter) += 1;
                        let rx_hex = raw.iter().map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(" ");
                        let _ = handle.emit("traffic-event", &TrafficLog {
                            direction: "RX".into(),
                            hex: rx_hex,
                            timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
                            port: Some(port_name.clone()),
                        });

                        if let Some(decoded) = decode_modbus_pdu(&raw, Some(&port_name)) {
                            // Dedicated machine filter per port check
                            let is_machine_allowed = match &machine_filter {
                                PortMachineFilter::All => {
                                    let m_lock = safe_lock(&machines);
                                    m_lock.iter().any(|m| m.unit_id == decoded.unit_id && (m.port.is_none() || m.port.as_deref() == Some(&port_name)))
                                }
                                PortMachineFilter::WashersOnly => {
                                    let m_lock = safe_lock(&machines);
                                    m_lock.iter().any(|m| m.unit_id == decoded.unit_id && m.machine_type == MachineType::Washer && (m.port.is_none() || m.port.as_deref() == Some(&port_name)))
                                }
                                PortMachineFilter::DryersOnly => {
                                    let m_lock = safe_lock(&machines);
                                    m_lock.iter().any(|m| m.unit_id == decoded.unit_id && m.machine_type == MachineType::Dryer && (m.port.is_none() || m.port.as_deref() == Some(&port_name)))
                                }
                                PortMachineFilter::Custom(ids) => {
                                    let m_lock = safe_lock(&machines);
                                    m_lock.iter().any(|m| ids.contains(&decoded.unit_id) && m.unit_id == decoded.unit_id && (m.port.is_none() || m.port.as_deref() == Some(&port_name)))
                                }
                            };

                            if !is_machine_allowed {
                                // Frame addressed to a slave not on this port bus — ignore silently per Modbus RTU spec
                                continue;
                            }

                            let _ = handle.emit("modbus-frame", &decoded);

                            let fault = safe_lock(&fault_cfg).clone();

                            if fault.timeout {
                                for _ in 0..40 {
                                    if stop_flag.load(Ordering::SeqCst) { break 'reconnect; }
                                    std::thread::sleep(Duration::from_millis(50));
                                }
                                let _ = port.clear(serialport::ClearBuffer::Input);
                                frame.clear();
                                continue;
                            }
                            if fault.exception_code > 0 {
                                let exc = vec![decoded.unit_id, 0x80 | decoded.function_code, fault.exception_code];
                                let crc = crc16(&exc);
                                let mut resp = exc;
                                resp.push((crc & 0xFF) as u8);
                                resp.push((crc >> 8) as u8);
                                let _ = port.write_all(&resp);
                                let _ = port.flush();
                                continue;
                            }

                            let response: Option<Vec<u8>> = {
                                let mut m_lock  = safe_lock(&machines);
                                let cfg_lock    = safe_lock(&config);
                                let target_idx = find_target_machine_idx(&m_lock, decoded.unit_id, &port_name, &machine_filter);

                                let machine = target_idx.map(|idx| &mut m_lock[idx]);

                                if let Some(m) = machine {
                                    let map = match m.machine_type {
                                        MachineType::Washer => &cfg_lock.washer_mapping,
                                        MachineType::Dryer  => &cfg_lock.dryer_mapping,
                                    };
                                    match decoded.function_code {
                                        0x01 | 0x02 => {
                                            fc01_response(decoded.unit_id, decoded.address, decoded.quantity, m)
                                        }
                                        0x03 | 0x04 => {
                                            fc03_response_dynamic(decoded.unit_id, decoded.address, decoded.quantity, m, map, &cfg_lock)
                                        }
                                        0x05 => {
                                            apply_coil_write_to_machine(decoded.address, decoded.quantity, m, &cfg_lock, map, &handle);
                                            Some(write_echo_response(&raw))
                                        }
                                        0x06 => {
                                            apply_write_to_machine(decoded.address, decoded.quantity, m, &cfg_lock, map, &handle);
                                            Some(write_echo_response(&raw))
                                        }
                                        0x10 => {
                                            let count = decoded.quantity;
                                            let byte_count = raw[6] as u16;
                                            if byte_count != count * 2 {
                                                None
                                            } else {
                                                // FC16 frame layout: [uid, 0x10, addr_hi, addr_lo, qty_hi, qty_lo, byte_count, data..., crc_lo, crc_hi]
                                                for i in 0..count {
                                                    let idx = 7 + (i as usize) * 2;
                                                    if idx + 1 < raw.len().saturating_sub(2) {
                                                        let val = u16::from_be_bytes([raw[idx], raw[idx + 1]]);
                                                        apply_write_to_machine(decoded.address.saturating_add(i), val, m, &cfg_lock, map, &handle);
                                                    }
                                                }
                                                let echo_payload = raw[..6].to_vec();
                                                let echo_crc = crc16(&echo_payload);
                                                let mut echo_frame = echo_payload;
                                                echo_frame.push((echo_crc & 0xFF) as u8);
                                                echo_frame.push((echo_crc >> 8) as u8);
                                                Some(echo_frame)
                                            }
                                        }
                                        _ => None,
                                    }
                                } else { None }
                            };

                            if let Some(mut resp) = response {
                                if fault.crc_error && resp.len() >= 2 {
                                    let n = resp.len();
                                    resp[n-1] ^= 0xFF;
                                }

                                let tx_hex = resp.iter().map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(" ");
                                if let Err(e) = port.write_all(&resp).and_then(|_| port.flush()) {
                                    modbus_connected.store(false, Ordering::SeqCst);
                                    frame.clear();
                                    let _ = handle.emit("log-event", &LogEntry {
                                        timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
                                        level: "WARN".into(),
                                        message: format!("Modbus: Write failed on {} ({}) — reconnecting in 3s…", port_name, e),
                                    });
                                    for _ in 0..30 {
                                        if stop_flag.load(Ordering::SeqCst) { break 'reconnect; }
                                        std::thread::sleep(Duration::from_millis(100));
                                    }
                                    continue 'reconnect;
                                }
                                *safe_lock(&tx_counter) += 1;
                                let _ = handle.emit("traffic-event", &TrafficLog {
                                    direction: "TX".into(),
                                    hex: tx_hex,
                                    timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
                                    port: Some(port_name.clone()),
                                });

                                if matches!(decoded.function_code, 0x05 | 0x06 | 0x10) {
                                    let _ = handle.emit("machines-updated", ());
                                }
                            }
                        }
                    }
                }
                Ok(_) => {}
                Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => {
                    // Port disconnected or fatal I/O error — attempt auto-reconnect
                    modbus_connected.store(false, Ordering::SeqCst);
                    frame.clear();
                    let _ = handle.emit("log-event", &LogEntry {
                        timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
                        level: "WARN".into(),
                        message: format!("Modbus: Port {} disconnected ({}) — reconnecting in 3s…", port_name, e),
                    });
                    let mut cancelled = false;
                    for _ in 0..30 {
                        if stop_flag.load(Ordering::SeqCst) { cancelled = true; break; }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    if cancelled { break 'reconnect; }
                    continue 'reconnect;
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    modbus_connected.store(false, Ordering::SeqCst);
    let _ = handle.emit("log-event", &LogEntry {
        timestamp: chrono::Local::now().format("%H:%M:%S%.3f").to_string(),
        level: "MODBUS".into(),
        message: format!("Modbus: Server stopped on {}", port_name),
    });
}

// ============================================================
// HELPER: START PORT SERVER
// ============================================================

pub fn start_port_server_internal(
    port: String,
    baud: u32,
    machine_filter: PortMachineFilter,
    state: &AppState,
    handle: AppHandle,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    let port = port.trim().to_string();

    let mut workers = safe_lock(&state.modbus_workers);
    if let Some(existing) = workers.get(&port) {
        if existing.connected.load(Ordering::SeqCst) || !existing.stop_flag.load(Ordering::SeqCst) {
            return Err(format!("Modbus server on port {} is already running", port));
        }
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let connected = Arc::new(AtomicBool::new(false));
    let rx_counter = Arc::new(Mutex::new(0));
    let tx_counter = Arc::new(Mutex::new(0));

    let worker = crate::state::ActivePortWorker {
        port: port.clone(),
        baud,
        machine_filter: machine_filter.clone(),
        stop_flag: Arc::clone(&stop_flag),
        connected: Arc::clone(&connected),
        rx_counter: Arc::clone(&rx_counter),
        tx_counter: Arc::clone(&tx_counter),
    };
    workers.insert(port.clone(), worker);
    drop(workers);

    let machines          = Arc::clone(&state.machines);
    let config            = Arc::clone(&state.config);
    let fault_cfg         = Arc::clone(&state.fault_config);
    let port_clone        = port.clone();
    let conn_clone        = Arc::clone(&connected);

    std::thread::spawn(move || {
        modbus_server_thread(
            port_clone,
            baud,
            machine_filter,
            stop_flag,
            machines,
            config,
            fault_cfg,
            rx_counter,
            tx_counter,
            handle,
            conn_clone,
        );
    });

    state.emit_log("MODBUS", &format!("Modbus: Server started on {}", port));
    Ok(())
}

// ============================================================
// TAURI COMMANDS — Modbus Server
// ============================================================

#[tauri::command]
pub fn list_serial_ports() -> Vec<String> {
    serialport::available_ports()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.port_name)
        .collect()
}

#[tauri::command]
pub fn get_modbus_status(state: State<AppState>) -> crate::types::ModbusStatus {
    use std::sync::atomic::Ordering;

    let workers = safe_lock(&state.modbus_workers);
    let cfg = safe_lock(&state.config);

    let mut port_statuses: Vec<crate::types::PortStatus> = Vec::new();
    let mut seen_ports = std::collections::HashSet::new();

    let mut total_rx = 0u64;
    let mut total_tx = 0u64;
    let mut any_connected = false;
    let mut active_port_names = Vec::new();

    // 1. Configured ports from settings
    for port_cfg in &cfg.ports {
        seen_ports.insert(port_cfg.port.clone());
        if let Some(worker) = workers.get(&port_cfg.port) {
            let is_conn = worker.connected.load(Ordering::SeqCst);
            let rx = *safe_lock(&worker.rx_counter);
            let tx = *safe_lock(&worker.tx_counter);
            total_rx += rx;
            total_tx += tx;
            if is_conn {
                any_connected = true;
                active_port_names.push(port_cfg.port.clone());
            }
            port_statuses.push(crate::types::PortStatus {
                port: port_cfg.port.clone(),
                baud: worker.baud,
                connected: is_conn,
                rx_count: rx,
                tx_count: tx,
                machine_filter: worker.machine_filter.clone(),
                auto_connect: port_cfg.auto_connect,
            });
        } else {
            port_statuses.push(crate::types::PortStatus {
                port: port_cfg.port.clone(),
                baud: port_cfg.baud,
                connected: false,
                rx_count: 0,
                tx_count: 0,
                machine_filter: port_cfg.machine_filter.clone(),
                auto_connect: port_cfg.auto_connect,
            });
        }
    }

    // 2. Active workers not in config.ports
    for (port_name, worker) in workers.iter() {
        if !seen_ports.contains(port_name) {
            let is_conn = worker.connected.load(Ordering::SeqCst);
            let rx = *safe_lock(&worker.rx_counter);
            let tx = *safe_lock(&worker.tx_counter);
            total_rx += rx;
            total_tx += tx;
            if is_conn {
                any_connected = true;
                active_port_names.push(port_name.clone());
            }
            port_statuses.push(crate::types::PortStatus {
                port: port_name.clone(),
                baud: worker.baud,
                connected: is_conn,
                rx_count: rx,
                tx_count: tx,
                machine_filter: worker.machine_filter.clone(),
                auto_connect: false,
            });
        }
    }

    let summary_port = if !active_port_names.is_empty() {
        active_port_names.join(", ")
    } else {
        safe_lock(&state.modbus_port).clone()
    };
    let summary_baud = port_statuses.first().map(|p| p.baud).unwrap_or(9600);

    state.modbus_connected.store(any_connected, Ordering::SeqCst);
    *safe_lock(&state.modbus_rx) = total_rx;
    *safe_lock(&state.modbus_tx) = total_tx;

    crate::types::ModbusStatus {
        connected: any_connected,
        port: summary_port,
        baud: summary_baud,
        rx_count: total_rx,
        tx_count: total_tx,
        ports: port_statuses,
    }
}

#[tauri::command]
pub fn start_modbus_server(
    port: String,
    baud: u32,
    machine_filter: Option<PortMachineFilter>,
    state: State<AppState>,
    app: AppHandle,
) -> Result<(), String> {
    // Validate baud rate
    if !matches!(baud, 1200 | 2400 | 4800 | 9600 | 19200 | 38400 | 57600 | 115200) {
        return Err(format!("Invalid baud rate: {}. Supported: 1200, 2400, 4800, 9600, 19200, 38400, 57600, 115200", baud));
    }

    let filter = machine_filter.unwrap_or_else(|| {
        let cfg = safe_lock(&state.config);
        cfg.ports.iter()
            .find(|p| p.port == port)
            .map(|p| p.machine_filter.clone())
            .unwrap_or(PortMachineFilter::All)
    });

    start_port_server_internal(port.clone(), baud, filter.clone(), &state, app)?;

    // Persist to configuration
    {
        let mut cfg = safe_lock(&state.config);
        cfg.auto_start = true;
        cfg.last_port  = port.clone();
        cfg.last_baud  = baud;
        if let Some(existing) = cfg.ports.iter_mut().find(|p| p.port == port) {
            existing.baud = baud;
            existing.machine_filter = filter;
            existing.auto_connect = true;
        } else {
            cfg.ports.push(crate::types::PortSetting {
                port: port.clone(),
                baud,
                machine_filter: filter,
                auto_connect: true,
            });
        }
    }
    state.save_config();

    Ok(())
}

#[tauri::command]
pub fn stop_modbus_server(port: Option<String>, state: State<AppState>) -> Result<(), String> {
    use std::sync::atomic::Ordering;

    let mut workers = safe_lock(&state.modbus_workers);

    if let Some(target_port) = port {
        if let Some(worker) = workers.remove(&target_port) {
            worker.stop_flag.store(true, Ordering::SeqCst);
            worker.connected.store(false, Ordering::SeqCst);

            {
                let mut cfg = safe_lock(&state.config);
                if let Some(p) = cfg.ports.iter_mut().find(|p| p.port == target_port) {
                    p.auto_connect = false;
                }
            }
            let any_connected = workers.values().any(|w| w.connected.load(Ordering::SeqCst));
            state.modbus_connected.store(any_connected, Ordering::SeqCst);
            drop(workers);
            state.save_config();
            state.emit_log("MODBUS", &format!("Modbus: Server stopped on {}", target_port));
            Ok(())
        } else {
            Err(format!("Port {} is not running", target_port))
        }
    } else {
        // Stop all ports
        for (port_name, worker) in workers.drain() {
            worker.stop_flag.store(true, Ordering::SeqCst);
            worker.connected.store(false, Ordering::SeqCst);
            state.emit_log("MODBUS", &format!("Modbus: Server stopped on {}", port_name));
        }
        drop(workers);
        {
            let mut cfg = safe_lock(&state.config);
            cfg.auto_start = false;
            for p in cfg.ports.iter_mut() {
                p.auto_connect = false;
            }
        }
        state.save_config();
        state.modbus_connected.store(false, Ordering::SeqCst);
        Ok(())
    }
}

#[tauri::command]
pub fn start_all_modbus_servers(state: State<AppState>, app: AppHandle) -> Result<(), String> {
    let ports_to_start: Vec<(String, u32, PortMachineFilter)> = {
        let cfg = safe_lock(&state.config);
        cfg.ports.iter().map(|p| (p.port.clone(), p.baud, p.machine_filter.clone())).collect()
    };

    if ports_to_start.is_empty() {
        return Err("No ports configured to start".into());
    }

    let mut started = 0;
    for (port, baud, filter) in ports_to_start {
        if start_port_server_internal(port.clone(), baud, filter.clone(), &state, app.clone()).is_ok() {
            started += 1;
        }
    }

    {
        let mut cfg = safe_lock(&state.config);
        cfg.auto_start = true;
        for p in cfg.ports.iter_mut() {
            p.auto_connect = true;
        }
    }
    state.save_config();
    state.emit_log("MODBUS", &format!("Modbus: Started {} ports", started));
    Ok(())
}

#[tauri::command]
pub fn stop_all_modbus_servers(state: State<AppState>) -> Result<(), String> {
    stop_modbus_server(None, state)
}

#[tauri::command]
pub fn save_port_config(
    port: String,
    baud: u32,
    machine_filter: PortMachineFilter,
    auto_connect: bool,
    state: State<AppState>,
) -> Result<(), String> {
    let mut cfg = safe_lock(&state.config);
    if let Some(existing) = cfg.ports.iter_mut().find(|p| p.port == port) {
        existing.baud = baud;
        existing.machine_filter = machine_filter;
        existing.auto_connect = auto_connect;
    } else {
        cfg.ports.push(crate::types::PortSetting {
            port: port.clone(),
            baud,
            machine_filter,
            auto_connect,
        });
    }
    drop(cfg);
    state.save_config();
    Ok(())
}

#[tauri::command]
pub fn remove_port_config(port: String, state: State<AppState>) -> Result<(), String> {
    use std::sync::atomic::Ordering;

    // Stop worker if running
    let mut workers = safe_lock(&state.modbus_workers);
    if let Some(worker) = workers.remove(&port) {
        worker.stop_flag.store(true, Ordering::SeqCst);
        worker.connected.store(false, Ordering::SeqCst);
    }
    let any_connected = workers.values().any(|w| w.connected.load(Ordering::SeqCst));
    state.modbus_connected.store(any_connected, Ordering::SeqCst);
    drop(workers);

    // Remove from settings
    {
        let mut cfg = safe_lock(&state.config);
        cfg.ports.retain(|p| p.port != port);
    }
    state.save_config();
    state.emit_log("MODBUS", &format!("Modbus: Removed port configuration for {}", port));
    Ok(())
}

#[tauri::command]
pub fn set_fault_mode(config: FaultConfig, state: State<AppState>) -> Result<(), String> {
    *safe_lock(&state.fault_config) = config;
    Ok(())
}

#[tauri::command]
pub fn get_fault_config(state: State<AppState>) -> FaultConfig {
    safe_lock(&state.fault_config).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_fc03_words(frame: &[u8]) -> Vec<u16> {
        let byte_count = frame[2] as usize;
        (0..byte_count / 2)
            .map(|i| u16::from_be_bytes([frame[3 + i * 2], frame[3 + i * 2 + 1]]))
            .collect()
    }

    #[test]
    fn washer_fc03_status_block_maps_manual_registers() {
        let cfg = SimulatorConfig::default();
        let map = &cfg.washer_mapping;
        let mut m = Machine::new_washer(1, 1, None);
        m.program = 2;
        m.coins = 40;
        m.total_coins = 120;
        m.time_remaining = 750; // 12m 30s
        m.water_level = 25;
        m.temperature = 45.0;
        m.rpm = 600;

        let resp = fc03_response_dynamic(1, 800, 37, &m, map, &cfg).expect("fc03 response");
        let words = decode_fc03_words(&resp);
        assert_eq!(words.len(), 37);
        assert_eq!(words[0], 25);  // 801 water level
        assert_eq!(words[1], 45);  // 802 temp
        assert_eq!(words[10], 12); // 811 program remain min
        assert_eq!(words[11], 30); // 812 program remain sec
        assert_eq!(words[12], 600);// 813 rpm
        assert_eq!(words[13], 12); // 814 total coins (120 THB / 10 = 12 coins)
        assert_eq!(words[17], 2);  // 818 program
        assert_eq!(words[34], 4);  // 835 current coins (40 THB / 10 = 4 coins)
        assert_eq!(words[35], 12); // 836 cashbox coins (120 THB / 10 = 12 coins)
        assert_eq!(words[4], 0);   // 805 door closed -> 0

        m.door_status = 1; // Opened
        let open_resp = fc03_response_dynamic(1, 800, 37, &m, map, &cfg).expect("fc03 open");
        let open_words = decode_fc03_words(&open_resp);
        assert_eq!(open_words[4], 136); // 805 door open -> 136
    }

    #[test]
    fn dryer_fc03_and_fc01_map_program_and_alarm_coils() {
        let cfg = SimulatorConfig::default();
        let map = &cfg.dryer_mapping;
        let mut m = Machine::new_dryer(1, 1, None);
        m.program = 3;
        m.coins = 20;
        m.total_coins = 200;
        m.time_remaining = 185; // 3m 05s
        m.error_code = 13;

        let resp = fc03_response_dynamic(1, 800, 37, &m, map, &cfg).expect("fc03 response");
        let words = decode_fc03_words(&resp);
        assert_eq!(words[5], 3);   // 806 remain min
        assert_eq!(words[6], 5);   // 807 remain sec
        assert_eq!(words[8], 3);   // 809 programNo
        assert_eq!(words[33], 2);  // 834 current coins (20 THB / 10 = 2 coins)
        assert_eq!(words[35], 20); // 836 total coins (200 THB / 10 = 20 coins)

        let coils = fc01_response(1, 32, 15, &m).expect("fc01 response");
        // LB34 is index 1 (bit 1 of byte 0) -> 0x02
        assert_eq!(coils[3] & 0x02, 0x02);
    }

    #[test]
    fn washer_write_306_selects_program_and_305_inserts_coins_without_overlap() {
        let cfg = SimulatorConfig::default();
        let map = &cfg.washer_mapping;
        let mut m = Machine::new_washer(1, 1, None);
        m.program = 1;
        m.coins = 0;

        // KH18070HSE 4X307 (PDU 306 = 0x0132): Select program P3 — must NOT add coins
        apply_write_core(306, 3, &mut m, &cfg, map);
        assert_eq!(m.program, 3);
        assert_eq!(m.coins, 0);

        // KH18070HSE 4X306 (PDU 305 = 0x0131): Insert 1 coin — must NOT trigger washer STOP
        apply_write_core(305, 1, &mut m, &cfg, map);
        assert_eq!(m.coins, 10);
        assert_eq!(m.program, 3);

        // Starting P3 (50 THB) with only 10 THB must be rejected (no double x10 bug)
        apply_write_core(302, 1, &mut m, &cfg, map);
        assert_eq!(m.state, crate::types::MachineState::Idle);
        assert_eq!(m.coins, 10);

        // Insert 4 more coins -> total 50 THB -> start P3 cleanly with 0 change
        apply_write_core(305, 4, &mut m, &cfg, map);
        assert_eq!(m.coins, 50);
        let resp_before = fc03_response_dynamic(1, 800, 37, &m, map, &cfg).expect("fc03");
        let words_before = decode_fc03_words(&resp_before);
        assert_eq!(words_before[34], 5); // 5X835 = 5 coins

        // KH18070HSE 4X303 (PDU 302 = 0x012E): Start
        apply_write_core(302, 1, &mut m, &cfg, map);
        assert_eq!(m.state, crate::types::MachineState::Filling);
        assert_eq!(m.program, 3);
        assert_eq!(m.coins, 0);
        assert_eq!(m.total_coins, 50);

        let resp_after = fc03_response_dynamic(1, 800, 37, &m, map, &cfg).expect("fc03");
        let words_after = decode_fc03_words(&resp_after);
        assert_eq!(words_after[17], 3); // 5X818 = program 3
        assert_eq!(words_after[34], 0); // 5X835 = 0 coins remaining
        assert_eq!(words_after[13], 5); // 5X814 = 5 total coins

        // KH18070HSE 4X305 (PDU 304 = 0x0130): Stop
        apply_write_core(304, 1, &mut m, &cfg, map);
        assert_eq!(m.state, crate::types::MachineState::Idle);
    }

    #[test]
    fn write_ten_or_more_coins_converts_coin_count_not_baht() {
        let cfg = SimulatorConfig::default();
        let map = &cfg.washer_mapping;
        let mut m = Machine::new_washer(1, 1, None);

        // 10 coins on 4X306 (PDU 305) = 100 THB (10 coins), NOT 10 THB
        apply_write_core(305, 10, &mut m, &cfg, map);
        assert_eq!(m.coins, 100);
        let resp = fc03_response_dynamic(1, 800, 37, &m, map, &cfg).expect("fc03");
        let words = decode_fc03_words(&resp);
        assert_eq!(words[34], 10);
    }

    #[test]
    fn dryer_write_sequence_program_coins_start_topup_and_stop() {
        let cfg = SimulatorConfig::default();
        let map = &cfg.dryer_mapping;
        let mut m = Machine::new_dryer(2, 1, None);

        // Select P3 (50 THB, 50 min), insert 5 coins, start
        apply_write_core(306, 3, &mut m, &cfg, map);
        assert_eq!(m.program, 3);
        assert_eq!(m.coins, 0);

        apply_write_core(305, 5, &mut m, &cfg, map);
        assert_eq!(m.coins, 50);

        apply_write_core(302, 1, &mut m, &cfg, map);
        assert_eq!(m.state, crate::types::MachineState::Drying);
        assert_eq!(m.coins, 0);
        assert_eq!(m.total_coins, 50);
        let base_remain = m.time_remaining;

        // Mid-cycle top-up: 2 coins (20 THB) = +10 min (+600s)
        apply_write_core(305, 2, &mut m, &cfg, map);
        assert_eq!(m.time_remaining, base_remain + 600);
        assert_eq!(m.total_coins, 70);

        let dryer_state_reg = |m: &Machine| {
            let resp = fc03_response_dynamic(1, 800, 37, m, map, &cfg).expect("fc03");
            decode_fc03_words(&resp)[3]
        };
        assert_eq!(dryer_state_reg(&m), 2); // Drying

        // Dryer 4X304 (PDU 303): drying (2) -> cool-down (3) -> finish (4) -> idle (1)
        apply_write_core(303, 1, &mut m, &cfg, map);
        assert_eq!(m.state, crate::types::MachineState::Drying);
        assert_eq!(m.current_step, 1);
        assert!(m.time_remaining > 0 && m.time_remaining < base_remain);
        assert_eq!(dryer_state_reg(&m), 3); // Cool Down

        apply_write_core(303, 1, &mut m, &cfg, map);
        assert_eq!(m.state, crate::types::MachineState::Completed);
        assert_eq!(m.time_remaining, 0);
        assert_eq!(dryer_state_reg(&m), 4); // Finish

        apply_write_core(303, 1, &mut m, &cfg, map);
        assert_eq!(m.state, crate::types::MachineState::Idle);
        assert_eq!(dryer_state_reg(&m), 1); // Standby / Idle
    }

    #[test]
    fn washer_advance_303_steps_through_fill_wash_rinse_spin_to_completed() {
        let cfg = SimulatorConfig::default();
        let map = &cfg.washer_mapping;
        let mut m = Machine::new_washer(1, 1, None);

        // Start P2 (45 min: Fill 13m -> Wash 20m -> Rinse 6m -> Spin 6m)
        apply_write_core(306, 2, &mut m, &cfg, map);
        apply_write_core(305, 4, &mut m, &cfg, map);
        apply_write_core(302, 1, &mut m, &cfg, map);
        assert_eq!(m.state, crate::types::MachineState::Filling);

        let step_no = |m: &Machine| {
            let resp = fc03_response_dynamic(1, 800, 37, m, map, &cfg).expect("fc03");
            decode_fc03_words(&resp)[18]
        };
        assert_eq!(step_no(&m), 1); // Fill

        // KH18070HSE 4X304 (PDU 303): Fill -> Wash -> Rinse -> Spin -> Completed
        apply_write_core(303, 1, &mut m, &cfg, map);
        assert_eq!(m.state, crate::types::MachineState::Washing);
        assert_eq!(step_no(&m), 2);

        apply_write_core(303, 1, &mut m, &cfg, map);
        assert_eq!(m.state, crate::types::MachineState::Rinsing);
        assert_eq!(step_no(&m), 3);

        apply_write_core(303, 1, &mut m, &cfg, map);
        assert_eq!(m.state, crate::types::MachineState::Spinning);
        assert_eq!(step_no(&m), 4);

        apply_write_core(303, 1, &mut m, &cfg, map);
        assert_eq!(m.state, crate::types::MachineState::Completed);
        assert_eq!(m.time_remaining, 0);
        assert_eq!(step_no(&m), 0); // Standby
    }

    #[test]
    fn fc16_extracts_register_value_from_byte_7_not_crc() {
        // Write 1 register @ 306 (0x0132) = 3: [uid, 0x10, 0x01, 0x32, 0x00, 0x01, 0x02, 0x00, 0x03, crc_lo, crc_hi]
        let mut raw = vec![0x01, 0x10, 0x01, 0x32, 0x00, 0x01, 0x02, 0x00, 0x03];
        let crc = crc16(&raw);
        raw.push((crc & 0xFF) as u8);
        raw.push((crc >> 8) as u8);

        let idx = 7usize;
        assert!(idx + 1 < raw.len().saturating_sub(2));
        let val = u16::from_be_bytes([raw[idx], raw[idx + 1]]);
        assert_eq!(val, 3);
    }

    #[test]
    fn target_idx_respects_machine_filter_when_washer_and_dryer_share_unit_id() {
        let machines = vec![
            Machine::new_washer(1, 1, None),
            Machine::new_dryer(2, 1, None),
        ];
        assert_eq!(
            find_target_machine_idx(&machines, 1, "tcp://0.0.0.0:5020", &PortMachineFilter::WashersOnly),
            Some(0)
        );
        assert_eq!(
            find_target_machine_idx(&machines, 1, "tcp://0.0.0.0:5021", &PortMachineFilter::DryersOnly),
            Some(1)
        );
    }
}
