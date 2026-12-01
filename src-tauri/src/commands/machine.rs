// Path: src-tauri/src/commands/machine.rs
// Tauri commands for machine CRUD and operator control actions.

use tauri::State;

use crate::programs::{get_program_duration, get_program_price};
use crate::state::{AppState, safe_lock};
use crate::types::{Machine, MachineState, MachineType};

// ── CRUD ─────────────────────────────────────────────────────

#[tauri::command]
pub fn get_all_machines(state: State<AppState>) -> Vec<Machine> {
    safe_lock(&state.machines).clone()
}

#[tauri::command]
pub fn add_machine(
    machine_type_str: String,
    unit_id: u8,
    port: Option<String>,
    state: State<AppState>,
) -> Result<Machine, String> {
    if unit_id == 0 || unit_id > 247 {
        return Err("Unit ID must be between 1 and 247".into());
    }

    let clean_port = port.and_then(|p| {
        let trimmed = p.trim().to_string();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
            None
        } else {
            Some(trimmed)
        }
    });

    let machine = {
        let mut m = safe_lock(&state.machines);
        // Unit ID can be identical across DIFFERENT specific ports.
        // It must be unique on the SAME port, and cannot overlap with 'All Ports':
        if m.iter().any(|existing| {
            existing.unit_id == unit_id && (existing.port.is_none() || clean_port.is_none() || existing.port == clean_port)
        }) {
            let port_desc = clean_port.as_deref().unwrap_or("All Ports");
            return Err(format!("Unit ID {} is already in use on {}", unit_id, port_desc));
        }

        let next_id = m.iter().map(|item| item.id).max().unwrap_or(0) + 1;

        let machine = if machine_type_str == "Washer" {
            Machine::new_washer(next_id, unit_id, clean_port.clone())
        } else {
            Machine::new_dryer(next_id, unit_id, clean_port.clone())
        };
        m.push(machine.clone());
        machine
    };

    state.save_machines();
    let port_desc = clean_port.as_deref().unwrap_or("All Ports");
    state.emit_log("INFO", &format!("User: Added new {} with Unit ID {} on {}", machine_type_str, unit_id, port_desc));
    Ok(machine)
}

#[tauri::command]
pub fn remove_machine(
    machine_id: Option<u32>,
    unit_id: Option<u32>,
    id: Option<u32>,
    state: State<AppState>,
) -> Result<(), String> {
    let target_id = machine_id.or(id).or(unit_id).ok_or("Missing machine ID")?;
    {
        let mut m = safe_lock(&state.machines);
        let pos = if let Some(p) = m.iter().position(|m| m.id == target_id) {
            p
        } else if let Some(p) = m.iter().position(|m| m.unit_id as u32 == target_id) {
            p
        } else {
            return Err("Machine not found".into());
        };
        m.remove(pos);
    }
    state.save_machines();
    state.emit_log("INFO", &format!("User: Removed machine #{}", target_id));
    Ok(())
}

// ── Operator controls ─────────────────────────────────────────

#[tauri::command]
pub fn insert_coin(machine_id: u32, amount: u32, state: State<AppState>) -> Result<Machine, String> {
    let mut m = safe_lock(&state.machines);
    let machine = m.iter_mut().find(|m| m.id == machine_id).ok_or("Machine not found")?;
    if machine.machine_type == MachineType::Dryer && machine.state == MachineState::Drying {
        // Mid-cycle top-up: 10 THB = +5 minutes (300 seconds)
        let extra_seconds = (amount / 10) * 300;
        machine.time_remaining = machine.time_remaining.saturating_add(extra_seconds);
        machine.total_coins = machine.total_coins.saturating_add(amount);
        state.emit_log("INFO", &format!("User: Mid-cycle top-up {}฿ (+{}s, remain={}s) on dryer #{}", amount, extra_seconds, machine.time_remaining, machine_id));
    } else {
        machine.coins = machine.coins.saturating_add(amount);
        state.emit_log("INFO", &format!("User: Inserted {}฿ into machine #{}", amount, machine_id));
    }
    Ok(machine.clone())
}

#[tauri::command]
pub fn clear_coins(machine_id: u32, state: State<AppState>) -> Result<Machine, String> {
    let mut m = safe_lock(&state.machines);
    let machine = m.iter_mut().find(|m| m.id == machine_id).ok_or("Machine not found")?;
    machine.coins = 0;
    state.emit_log("INFO", &format!("User: Cleared coins on machine #{}", machine_id));
    Ok(machine.clone())
}

#[tauri::command]
pub fn start_machine(machine_id: u32, state: State<AppState>) -> Result<Machine, String> {
    let mut m = safe_lock(&state.machines);
    let machine = m.iter_mut().find(|m| m.id == machine_id).ok_or("Machine not found")?;

    // Guard: door must be closed
    if machine.door_status == 1 {
        return Err("Cannot start: Door is OPEN. Please close it first.".into());
    }
    if machine.state != MachineState::Idle && machine.state != MachineState::Completed {
        return Err(format!("Cannot start: Machine is busy ({:?})", machine.state));
    }

    let cfg   = safe_lock(&state.config);
    let price = get_program_price(machine.machine_type, machine.program, &cfg);
    if machine.coins < price {
        return Err(format!("Insufficient coins (need ≥ {}฿, have {}฿)", price, machine.coins));
    }

    let extra_coins = machine.coins - price;
    let mut duration = get_program_duration(machine.machine_type, machine.program, &cfg);
    if machine.machine_type == MachineType::Dryer && extra_coins > 0 {
        // Dryer top-up: 10 THB = +5 minutes (300 seconds)
        let extra_seconds = (extra_coins / 10) * 300;
        duration += extra_seconds;
        machine.total_coins += extra_coins;
        machine.coins = 0;
    } else {
        machine.coins -= price;
    }

    machine.total_coins   += price;
    machine.time_remaining = duration;
    machine.door_status    = 5; // Locking
    machine.door_timer     = 2.0;

    if machine.machine_type == MachineType::Washer {
        machine.state       = MachineState::Filling;
        machine.water_level = 60;
    } else {
        machine.state       = MachineState::Drying;
        machine.temperature = 60.0;
    }
    state.emit_log("INFO", &format!("User: Started machine #{} P{}", machine_id, machine.program));
    Ok(machine.clone())
}

#[tauri::command]
pub fn stop_machine(machine_id: u32, state: State<AppState>) -> Result<Machine, String> {
    let mut m = safe_lock(&state.machines);
    let machine = m.iter_mut().find(|m| m.id == machine_id).ok_or("Machine not found")?;
    machine.state          = MachineState::Idle;
    machine.door_status    = 2;
    machine.rpm            = 0;
    machine.water_level    = 0;
    machine.temperature    = 25.0;
    machine.time_remaining = 0;
    state.emit_log("INFO", &format!("User: Emergency stop on machine #{}", machine_id));
    Ok(machine.clone())
}

/// Advances a running machine to the next program step (or finishes the cycle on the final step).
/// Shared between the UI "Next Step" button and Modbus `4X304` (PDU 303) `ADVANCE` writes.
pub fn advance_machine_step(machine: &mut Machine, cfg: &crate::types::SimulatorConfig) -> Option<(String, String)> {
    use crate::programs::{get_active_step_details, get_program_steps};

    let old = format!("{:?}", machine.state);

    if machine.state == MachineState::Completed {
        machine.state = MachineState::Idle;
        machine.current_step = 0;
        return Some((old, format!("{:?}", machine.state)));
    }

    if matches!(machine.state, MachineState::Idle | MachineState::Error) || machine.time_remaining == 0 {
        return None;
    }

    let steps = get_program_steps(machine.machine_type, machine.program, cfg);
    let (step_idx, _, _) = get_active_step_details(machine.machine_type, machine.program, machine.time_remaining, cfg);

    if step_idx + 1 < steps.len() {
        let next_idx = step_idx + 1;
        let next_step = &steps[next_idx];
        let next_remaining: u32 = steps[next_idx..].iter().map(|s| s.duration_mins * 60).sum();
        machine.time_remaining = next_remaining;
        machine.current_step = next_idx as u8;

        let name_lower = next_step.name.to_lowercase();
        if name_lower.contains("fill") {
            machine.state = MachineState::Filling;
        } else if name_lower.contains("wash") || name_lower.contains("soak") || name_lower.contains("pre") {
            machine.state = MachineState::Washing;
        } else if name_lower.contains("rins") {
            machine.state = MachineState::Rinsing;
        } else if name_lower.contains("spin") {
            machine.state = MachineState::Spinning;
        } else if name_lower.contains("dry") || name_lower.contains("heat") || name_lower.contains("cool") {
            machine.state = MachineState::Drying;
        }
        Some((old, format!("{:?} ({})", machine.state, next_step.name)))
    } else {
        machine.state = MachineState::Completed;
        machine.current_step = 0;
        machine.rpm = 0;
        machine.water_level = 0;
        machine.temperature = 25.0;
        machine.door_status = 2;
        machine.time_remaining = 0;
        Some((old, format!("{:?}", machine.state)))
    }
}

#[tauri::command]
pub fn advance_state(machine_id: u32, state: State<AppState>) -> Result<Machine, String> {
    let mut m = safe_lock(&state.machines);
    let cfg = safe_lock(&state.config);
    let machine = m.iter_mut().find(|m| m.id == machine_id).ok_or("Machine not found")?;

    if let Some((old, new)) = advance_machine_step(machine, &cfg) {
        state.emit_log("INFO", &format!("User: Advanced machine #{} {} → {}", machine_id, old, new));
    }
    Ok(machine.clone())
}

#[tauri::command]
pub fn set_program(machine_id: u32, program: u8, state: State<AppState>) -> Result<Machine, String> {
    let mut m = safe_lock(&state.machines);
    let machine = m.iter_mut().find(|m| m.id == machine_id).ok_or("Machine not found")?;
    if machine.state != MachineState::Idle && machine.state != MachineState::Completed {
        return Err("Cannot change program while running".into());
    }
    let cfg = safe_lock(&state.config);
    let progs = match machine.machine_type {
        MachineType::Washer => &cfg.washer_programs,
        MachineType::Dryer  => &cfg.dryer_programs,
    };
    if progs.iter().any(|p| p.id == program) {
        machine.program = program;
    } else if let Some(first_p) = progs.first() {
        machine.program = first_p.id;
    } else {
        return Err("No programs configured for this machine type".into());
    }
    state.emit_log("INFO", &format!("User: Machine #{} set to P{}", machine_id, machine.program));
    Ok(machine.clone())
}

#[tauri::command]
pub fn toggle_door(machine_id: u32, state: State<AppState>) -> Result<Machine, String> {
    let mut m = safe_lock(&state.machines);
    let machine = m.iter_mut().find(|m| m.id == machine_id).ok_or("Machine not found")?;
    match machine.door_status {
        1 => { machine.door_status = 2; state.emit_log("INFO", &format!("User: Closed door on machine #{}", machine_id)); }
        2 => { machine.door_status = 1; state.emit_log("INFO", &format!("User: Opened door on machine #{}", machine_id)); }
        3 => { machine.door_status = 6; machine.door_timer = 2.0; state.emit_log("INFO", &format!("User: Unlocking door on machine #{}", machine_id)); }
        _ => {}
    }
    Ok(machine.clone())
}

#[tauri::command]
pub fn toggle_door_lock(machine_id: u32, state: State<AppState>) -> Result<Machine, String> {
    let mut m = safe_lock(&state.machines);
    let machine = m.iter_mut().find(|m| m.id == machine_id).ok_or("Machine not found")?;
    if machine.door_status == 2 {
        machine.door_status = 5;
        machine.door_timer  = 2.0;
        state.emit_log("INFO", &format!("User: Locking door on machine #{}", machine_id));
    } else if machine.door_status == 3 {
        machine.door_status = 6;
        machine.door_timer  = 2.0;
        state.emit_log("INFO", &format!("User: Unlocking door on machine #{}", machine_id));
    }
    Ok(machine.clone())
}

#[tauri::command]
pub fn trigger_error(machine_id: u32, error_code: u32, state: State<AppState>) -> Result<Machine, String> {
    let mut m = safe_lock(&state.machines);
    let machine = m.iter_mut().find(|m| m.id == machine_id).ok_or("Machine not found")?;
    machine.state      = MachineState::Error;
    machine.error_code = error_code;
    let desc = match error_code {
        1 => { machine.temperature = 120.0; "Overheat" }
        2 => "Water Timeout",
        3 => "Drain Blockage",
        4 => "Door Sensor Fault",
        _ => "General Error",
    };
    state.emit_log("ERROR", &format!("User: Triggered E{:02} ({}) on machine #{}", error_code, desc, machine_id));
    Ok(machine.clone())
}

#[tauri::command]
pub fn clear_error(machine_id: u32, state: State<AppState>) -> Result<Machine, String> {
    let mut m = safe_lock(&state.machines);
    let machine = m.iter_mut().find(|m| m.id == machine_id).ok_or("Machine not found")?;
    machine.state       = MachineState::Idle;
    machine.error_code  = 0;
    machine.temperature = 25.0;
    machine.door_status = 2;
    state.emit_log("INFO", &format!("User: Cleared error on machine #{}", machine_id));
    Ok(machine.clone())
}

// ── Bulk operations ───────────────────────────────────────────

#[tauri::command]
pub fn bulk_start_machines(state: State<AppState>) -> Result<(), String> {
    let mut m   = safe_lock(&state.machines);
    let cfg     = safe_lock(&state.config);
    let mut count = 0u32;

    for machine in m.iter_mut() {
        if machine.state != MachineState::Idle { continue; }
        let price = get_program_price(machine.machine_type, machine.program, &cfg);
        if machine.coins >= price {
            machine.coins         -= price;
            machine.total_coins   += price;
            machine.door_status    = 3;
            machine.time_remaining = get_program_duration(machine.machine_type, machine.program, &cfg);
            if machine.machine_type == MachineType::Washer {
                machine.state       = MachineState::Filling;
                machine.water_level = 30;
            } else {
                machine.state       = MachineState::Drying;
                machine.temperature = 45.0;
            }
            count += 1;
        }
    }
    state.emit_log("INFO", &format!("Bulk: Started {} machines", count));
    Ok(())
}

#[tauri::command]
pub fn bulk_stop_machines(state: State<AppState>) -> Result<(), String> {
    let mut m = safe_lock(&state.machines);
    for machine in m.iter_mut() {
        machine.state          = MachineState::Idle;
        machine.door_status    = 2;
        machine.rpm            = 0;
        machine.water_level    = 0;
        machine.temperature    = 25.0;
        machine.time_remaining = 0;
    }
    state.emit_log("INFO", "Bulk: All machines stopped");
    Ok(())
}
