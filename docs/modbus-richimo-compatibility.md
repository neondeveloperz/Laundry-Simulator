# ความเข้ากันได้กับ Richimo (`flows-v4`) และความเสถียร Modbus RTU

เอกสารนี้สรุปการปรับปรุงฝั่ง Rust backend ([`src-tauri/src/modbus/mod.rs`](../src-tauri/src/modbus/mod.rs)) ของ **Laundry Simulator** ให้ทำงานร่วมกับ **Richimo Edge (`flows-v4`)** ได้ตรงตามคู่มือ PLC **KH18070HSE** (Washer) และ **KH28050HSA** (Dryer)

---

## 1. แก้ไขบั๊กคำสั่งเขียน FC16 (`0x10`) และการแมป Write Register (`300..306`)

- **บั๊กอ่านค่า FC16 ผิด offset**: โครงสร้าง Modbus RTU FC16 มี header 7 bytes (`unit_id[0] + fc[1] + addr[2..3] + qty[4..5] + byte_count[6]`) และข้อมูล register เริ่มที่ byte `7` แต่โค้ดเดิมอ่านที่ `raw[9 + i * 2]` ทำให้เมื่อ Richimo ส่งคำสั่งเขียนแบบ `quantity = 1` (11 bytes) ระบบไปอ่าน CRC 2 bytes ท้ายแทนค่าที่ส่งมา — แก้ให้อ่านจาก `raw[7 + i * 2]` และไม่ล้ำ CRC 2 bytes ท้าย
- **บั๊ก Write Register ชนกัน (0-based vs 1-based)**: โค้ดเดิมใน `apply_write_to_machine` รับทั้ง 0-based และ 1-based ซ้อนกัน ทำให้ `306` (`4X307` Select Program) โดน `is_coins` แย่งจับไปบวกเป็นเหรียญ และ `305=1` (`4X306` หยอด 1 เหรียญ) โดน `is_stop` ของเครื่องซักแย่งจับเป็น STOP — แก้ให้แมปตาม **0-based PDU (`Reg - 1`)** ตรงตามเฟรมตัวอย่างในคู่มือโรงงาน `KH18070HSE` / `KH28050HSA`:
  - `300` (`4X301`): Reset alarm / mute buzzer
  - `302` (`4X303`): Remote Start
  - `303` (`4X304`): Remote Next step (Dryer ใช้ตัวนี้แทน Stop)
  - `304` (`4X305`): Remote Stop (**เฉพาะ Washer**)
  - `305` (`4X306`): Remote Payment (**จำนวนเหรียญ**, `1 เหรียญ = 10 บาท`)
  - `306` (`4X307`): Select Program
- **หน่วยเหรียญบน Modbus (`COIN_VALUE_THB = 10`)**:
  - ฝั่ง Write (`4X306` / PDU `305`): รับเป็น **จำนวนเหรียญ** เสมอ (`value × 10` บาท รองรับ `>= 10` เหรียญ เช่น `10` เหรียญ = `100฿` ไม่ตกเงื่อนไข `< 10` แล้ว) และตัดการคูณ `×10` ซ้ำตอน `START` ออก
  - ฝั่ง Read (`5X835` / `5X814` / `5X836` ของ Washer และ `5X834` / `5X835` / `5X836` ของ Dryer): คืนเป็น **จำนวนเหรียญ (`thb / 10`)** ตรงตามคู่มือและ `flows-v4` ขณะที่ UI ยังแสดงยอดเป็นบาท (`฿`) ตามเดิม

---

## 2. Register & Coil Mapping ตามคู่มือ

- **Write (`FC06` / `FC16`)**: ใช้ **0-based PDU** (`300..306` = `4X301..4X307 - 1`) ตามเฟรมโรงงาน
- **Read (`FC03` / `FC04` / `FC01`)**: รองรับทั้ง **0-based PDU** (`800..836`, `32..46`) ที่ Richimo `flows-v4` ใช้ และ **1-based** (`801..837`, `33..47`) ตามคู่มือ

### Washer (`KH18070HSE`) — Holding Registers (`FC03` / `FC04`)

| Register (1-based) | ความหมาย | ค่าที่คืน |
|---|---|---|
| `801` | Actual water level (cm) | `m.water_level` |
| `802` | Actual temperature (°C) | `m.temperature` |
| `803` / `804` | Step remaining time (min / s) | `step_remain / 60`, `step_remain % 60` |
| `805` | Prompt / Error code | `m.error_code` (หรือ `136` เมื่อประตูเปิด) |
| `806` | Water level setting step | `0` (none), `1` (≤20), `2` (≤40), `3` (>40) |
| `807` | Water level setpoint (cm) | `step.target_water` (เมื่อกำลังทำงาน) |
| `808` | Temperature setpoint (°C) | `step.target_temp` หรือ `m.set_temp` |
| `809` | Running speed setpoint (RPM) | `step.target_rpm` หรือ `m.set_rpm` |
| `811` / `812` | Program remaining time (min / s) | `m.time_remaining / 60`, `m.time_remaining % 60` |
| `813` | Actual drum RPM | `m.rpm` |
| `814` | Total coin count | `m.total_coins / 10` (จำนวนเหรียญ) |
| `818` | Selected / Running program | `m.program` |
| `819` | Current step (`1`–`4`, `0` = idle) | `step_idx + 1` หรือ `0` |
| `833` / `834` | Total operating time (h / min) | `m.time_remaining / 3600`, `(m.time_remaining % 3600) / 60` |
| `835` | Current coins inserted | `m.coins / 10` (จำนวนเหรียญ) |
| `836` | Coin box count | `m.total_coins / 10` (จำนวนเหรียญ) |

### Dryer (`KH28050HSA`) — Holding Registers & Alarm Coils

| Register / Coil (1-based) | ความหมาย | ค่าที่คืน |
|---|---|---|
| `801` | Current temperature (°C) | `m.temperature` |
| `802` / `803` | Elapsed time (min / s) | `elapsed / 60`, `elapsed % 60` |
| `804` | State / Door (`0` เปิดประตู, `1` หยุด, `2` ทำงาน) | ตามสถานะประตู/เครื่อง |
| `805` | Temperature setpoint (°C) | `step.target_temp` หรือ `m.set_temp` |
| `806` / `807` | Program remaining time (min / s) | `m.time_remaining / 60`, `m.time_remaining % 60` |
| `809` / `307` | Selected program | `m.program` |
| `811` | Outlet temperature (°C) | `m.temperature` |
| `813` / `814` | Total operating time (h / min) | `m.time_remaining / 3600`, `(m.time_remaining % 3600) / 60` |
| `817` | Inlet temperature (°C) | `step.target_temp` หรือ `75` |
| `834` | Current coins inserted | `m.coins / 10` (จำนวนเหรียญ) |
| `835` / `836` | Coin box / Total coin count | `m.total_coins / 10` (จำนวนเหรียญ) |
| `LB18` (`18` / `19`) | Main alarm flag | `m.error_code > 0` |
| `LB33..LB47` (`32..47`) | Dryer alarm coils | `LB34` (`13`/`34`), `LB35` (`2`/`35`), `LB36` (`3`/`36`), `LB37` (`1`/`37`), `LB42` (`4`/`42`) และรหัสตรงตามเลข LB |

---

## 3. การปรับปรุงความเสถียร (Serial / Modbus RTU & TCP Server)

- **รองรับ Modbus TCP (`tcp://host:port`)**: เพิ่มโหมด `tcp://0.0.0.0:5020` / `tcp://0.0.0.0:5021` ใน `modbus_server_thread` (ใช้ helper `build_modbus_pdu_response` ร่วมกับ Serial RTU) สำหรับทดสอบร่วมกับ Node-RED / Docker บน macOS โดยไม่ต้องใช้ PTY (`serialport-rs` คืน `ENOTTY` บน macOS PTY)
- **กรองเครื่องปลายทางตาม `machine_filter` ทุกพอร์ต**: แก้ `find_target_machine_idx` ให้ตรวจ `washers_only` / `dryers_only` / `custom` แม้เครื่องซักและเครื่องอบใช้ `unit_id` ซ้ำกัน (`1`, `2`) และตั้ง `port: null`
- **ลด Serial Read Timeout** จาก `50ms` เป็น `10ms`: จับขอบเขต inter-frame silence (>5ms) และหยุด thread ตาม `stop_flag` ได้เร็วขึ้น
- **จำกัดขนาด RX Buffer**: ล้าง buffer พร้อมแจ้งเตือนเมื่อสะสมเกิน `512` bytes จาก noise บนสาย
- **ตรวจ Error ตอน Write / Flush**: เมื่อ `port.write_all` หรือ `port.flush` ล้มเหลว จะเปลี่ยนสถานะเป็น disconnected, ล้าง buffer และเข้า loop reconnect อัตโนมัติ (3 วินาที)
- **ปรับ `fault.timeout` ให้ไม่ค้าง**: แบ่ง sleep เป็นช่วงละ `50ms` เพื่อเช็ก `stop_flag` ได้ทันที และล้าง input buffer หลังจบ timeout
- **ป้องกัน `u16` Overflow**: ใช้ `saturating_add` ใน `fc01_response`, `fc03_response_dynamic` และลูปเขียน `0x10`

---

## 4. การทดสอบ

รัน unit test ฝั่ง Rust ใน `src-tauri`:

```bash
cd src-tauri && cargo test
```

ครอบคลุม:
- `washer_fc03_status_block_maps_manual_registers`
- `dryer_fc03_and_fc01_map_program_and_alarm_coils`
- `fc16_extracts_register_value_from_byte_7_not_crc`
- `target_idx_respects_machine_filter_when_washer_and_dryer_share_unit_id`
- `washer_write_306_selects_program_and_305_inserts_coins_without_overlap`
- `write_ten_or_more_coins_converts_coin_count_not_baht`
- `dryer_write_sequence_program_coins_start_topup_and_stop`
