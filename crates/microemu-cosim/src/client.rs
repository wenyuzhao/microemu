use crate::proto;
use crate::proto::emulator_message::Payload;
use anyhow::{Context, Result, anyhow, bail};
use microemu_core::{BusClaims, PeripheralAction};
use prost::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MAX_FRAME_BYTES: usize = 256 * 1024;

/// A decoded inbound message from `esp-emu`.
#[derive(Debug)]
pub struct CosimFrame {
    pub topic: String,
    pub message: proto::EmulatorMessage,
}

/// Convert `microemu-core` `BusClaims` into `esp_cosim.v1` protobuf `Claim` list.
pub fn build_claims(claims: &BusClaims) -> Vec<proto::Claim> {
    let mut out = Vec::new();

    // GPIO claims
    let mut drive_mask = 0u64;
    let mut watch_mask = 0u64;
    let mut pwm_mask = 0u64;
    let mut edge_mask = 0u64;
    for &p in &claims.gpio.drive_pins {
        if p < 64 {
            drive_mask |= 1u64 << p;
        }
    }
    for &p in &claims.gpio.watch_pins {
        if p < 64 {
            watch_mask |= 1u64 << p;
        }
    }
    for &p in &claims.gpio.pwm_pins {
        if p < 64 {
            pwm_mask |= 1u64 << p;
        }
    }
    for &p in &claims.gpio.edge_pins {
        if p < 64 {
            edge_mask |= 1u64 << p;
        }
    }
    if drive_mask != 0 || watch_mask != 0 || pwm_mask != 0 || edge_mask != 0 {
        out.push(proto::Claim {
            what: Some(proto::claim::What::Gpio(proto::GpioClaim {
                drive_pins: drive_mask,
                watch_pins: watch_mask,
                pwm_pins: pwm_mask,
                edge_pins: edge_mask,
            })),
        });
    }

    // I2C claims
    for c in &claims.i2c {
        out.push(proto::Claim {
            what: Some(proto::claim::What::I2c(proto::I2cClaim {
                addr: c.address as u32,
                scl_pin: Some(c.scl as u32),
                sda_pin: Some(c.sda as u32),
            })),
        });
    }

    // SPI claims
    for c in &claims.spi {
        out.push(proto::Claim {
            what: Some(proto::claim::What::Spi(proto::SpiClaim {
                cs_pin: Some(c.cs as u32),
                clk_pin: c.clk.map(|v| v as u32),
                mosi_pin: c.mosi.map(|v| v as u32),
                miso_pin: c.miso.map(|v| v as u32),
                wp_pin: c.wp.map(|v| v as u32),
                hd_pin: c.hd.map(|v| v as u32),
                cs_active_high: if c.cs_active_high { Some(true) } else { None },
            })),
        });
    }

    // UART claims
    for c in &claims.uart {
        out.push(proto::Claim {
            what: Some(proto::claim::What::Uart(proto::UartClaim {
                tx_pin: Some(c.tx as u32),
                rx_pin: Some(c.rx as u32),
            })),
        });
    }

    // Analog claims
    for &pin in &claims.analog_pins {
        out.push(proto::Claim {
            what: Some(proto::claim::What::Analog(proto::AnalogClaim {
                pin: pin as u32,
            })),
        });
    }

    // I2S claims
    for c in &claims.i2s {
        out.push(proto::Claim {
            what: Some(proto::claim::What::I2s(proto::I2sClaim {
                bclk_pin: None,
                ws_pin: None,
                dout_pin: c.data_out.map(|v| v as u32),
                din_pin: c.data_in.map(|v| v as u32),
            })),
        });
    }

    // DVP camera claims
    for c in &claims.dvp {
        out.push(proto::Claim {
            what: Some(proto::claim::What::Dvp(proto::DvpClaim {
                pclk_pin: c.pclk as u32,
                vsync_pin: c.vsync as u32,
                de_pin: Some(c.href as u32),
                hsync_pin: None,
                xclk_pin: c.xclk.map(|v| v as u32),
                data_pins: c.data_pins.iter().map(|&p| p as u32).collect(),
            })),
        });
    }

    // EN pin claim
    if claims.claim_en {
        out.push(proto::Claim {
            what: Some(proto::claim::What::En(proto::EnClaim {})),
        });
    }

    out
}

/// Convert a `PeripheralAction` into an outbound `esp_cosim.v1.EmulatorMessage`, if applicable.
pub fn action_to_proto(action: &PeripheralAction, dvp_session: u32) -> Option<proto::EmulatorMessage> {
    match action {
        PeripheralAction::DriveGpio { pin, high, at_ns } => Some(proto::EmulatorMessage {
            sim_time_ns: *at_ns,
            payload: Some(Payload::GpioDrive(proto::GpioDrive {
                pin: *pin as u32,
                level: *high,
            })),
        }),
        PeripheralAction::DrivePulses {
            pin,
            initial_high,
            durations_ns,
            at_ns,
        } => Some(proto::EmulatorMessage {
            sim_time_ns: *at_ns,
            payload: Some(Payload::PulseDrive(proto::PulseDrive {
                pin: *pin as u32,
                first_level: *initial_high,
                widths_ns: durations_ns.clone(),
            })),
        }),
        PeripheralAction::DriveAnalogMv { pin, mv, at_ns } => Some(proto::EmulatorMessage {
            sim_time_ns: *at_ns,
            payload: Some(Payload::AnalogDrive(proto::AnalogDrive {
                pin: *pin as u32,
                millivolts: *mv,
            })),
        }),
        PeripheralAction::UartRx { data, at_ns, .. } => Some(proto::EmulatorMessage {
            sim_time_ns: *at_ns,
            payload: Some(Payload::UartRx(proto::UartRx { data: data.clone() })),
        }),
        PeripheralAction::I2sIn {
            pcm_bytes, at_ns, ..
        } => Some(proto::EmulatorMessage {
            sim_time_ns: *at_ns,
            payload: Some(Payload::I2sIn(proto::I2sIn {
                pcm: pcm_bytes.clone(),
            })),
        }),
        PeripheralAction::CamFrame {
            width,
            height,
            fourcc,
            data,
            at_ns,
            ..
        } => Some(proto::EmulatorMessage {
            sim_time_ns: *at_ns,
            payload: Some(Payload::CamFrame(proto::CamFrame {
                data: data.clone(),
                end_of_frame: true,
                width: *width,
                height: *height,
                fourcc: u32::from_le_bytes(*fourcc),
                session: dvp_session,
            })),
        }),
        PeripheralAction::DriveEn { high, at_ns } => Some(proto::EmulatorMessage {
            sim_time_ns: *at_ns,
            payload: Some(Payload::EnDrive(proto::EnDrive { level: *high })),
        }),
        PeripheralAction::VirtualPinChanged { .. }
        | PeripheralAction::VirtualPwmChanged { .. }
        | PeripheralAction::Log { .. } => None,
    }
}

/// Framed TCP connection to `esp-emu --cosim-tcp`.
pub struct CosimConnection {
    stream: TcpStream,
    pub ack: proto::RegisterAck,
}

impl CosimConnection {
    pub async fn connect_and_register(
        addr: &str,
        name: &str,
        claims: Vec<proto::Claim>,
    ) -> Result<Self> {
        let stream = TcpStream::connect(addr)
            .await
            .with_context(|| format!("connecting to esp-emu cosim TCP at {addr} for '{name}'"))?;
        stream.set_nodelay(true)?;

        let mut conn = Self {
            stream,
            ack: proto::RegisterAck::default(),
        };

        let reg = proto::EmulatorMessage {
            sim_time_ns: 0,
            payload: Some(Payload::Register(proto::Register {
                proto_version: proto::ProtoVersion::Current as u32,
                name: name.to_string(),
                claims,
            })),
        };
        conn.send_message(&reg).await?;

        let frame = conn.recv_frame().await?;
        match frame.message.payload {
            Some(Payload::RegisterAck(ack)) => {
                if !ack.accepted {
                    bail!(
                        "esp-emu rejected registration for '{}': {}",
                        name,
                        ack.reject_reason
                    );
                }
                conn.ack = ack;
                Ok(conn)
            }
            other => Err(anyhow!(
                "expected RegisterAck for '{}', got {:?}",
                name,
                other
            )),
        }
    }

    pub async fn send_message(&mut self, msg: &proto::EmulatorMessage) -> Result<()> {
        let bytes = msg.encode_to_vec();
        if bytes.len() > MAX_FRAME_BYTES {
            bail!(
                "cosim outbound frame too large: {} bytes (max {})",
                bytes.len(),
                MAX_FRAME_BYTES
            );
        }
        let len = (bytes.len() as u32).to_le_bytes();
        self.stream.write_all(&len).await?;
        self.stream.write_all(&bytes).await?;
        Ok(())
    }

    pub async fn send_bus_reply(
        &mut self,
        correlation_id: u64,
        op: proto::BusOp,
        ack: bool,
        data: Vec<u8>,
        sim_time_ns: u64,
    ) -> Result<()> {
        let msg = proto::EmulatorMessage {
            sim_time_ns,
            payload: Some(Payload::BusReply(proto::BusReply {
                correlation_id,
                ack,
                data,
                op: op as i32,
            })),
        };
        self.send_message(&msg).await
    }

    pub async fn recv_frame(&mut self) -> Result<CosimFrame> {
        let mut len_buf = [0u8; 4];
        self.stream.read_exact(&mut len_buf).await?;
        let frame_len = u32::from_le_bytes(len_buf) as usize;
        if frame_len > MAX_FRAME_BYTES || frame_len < 2 {
            bail!("invalid cosim frame length: {frame_len}");
        }
        let mut buf = vec![0u8; frame_len];
        self.stream.read_exact(&mut buf).await?;

        let topic_len = u16::from_le_bytes([buf[0], buf[1]]) as usize;
        if 2 + topic_len > frame_len {
            bail!(
                "invalid cosim topic length {topic_len} in {frame_len}-byte frame"
            );
        }
        let topic = String::from_utf8_lossy(&buf[2..2 + topic_len]).into_owned();
        let message = proto::EmulatorMessage::decode(&buf[2 + topic_len..])
            .context("decoding esp_cosim.v1.EmulatorMessage")?;
        Ok(CosimFrame { topic, message })
    }
}
