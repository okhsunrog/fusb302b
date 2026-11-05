#![cfg_attr(not(any(test, feature = "std")), no_std)]

#[macro_use]
pub(crate) mod fmt;

mod token {
    pub const SOP1: u8 = 0x12;
    pub const SOP2: u8 = 0x13;
    pub const PACK_SYM: u8 = 0x80;
    pub const JAM_CRC: u8 = 0xFF;
    pub const EOP: u8 = 0x14;
    pub const TX_OFF: u8 = 0xFE;
    pub const TX_ON: u8 = 0xA1;

    // A mask to isolate the bits that identify a Start-of-Packet family token.
    pub const SOP_MASK: u8 = 0b1110_0000;

    // The expected pattern after masking for any SOP*, SOP', or SOP'' token.
    pub const SOP_PATTERN: u8 = 0b1110_0000;
}

use device_driver::{
    AsyncBufferInterface, AsyncRegisterInterface, BufferInterfaceBase, FieldsetMetadata,
    RegisterInterfaceBase,
};
use embedded_hal_async::i2c::I2c;
use thiserror::Error;

use embassy_time::{Duration, Instant, Timer, with_deadline};
use usbpd_traits::{Driver as SinkDriver, DriverRxError, DriverTxError};

device_driver::compile!(
    options: "--rust-defmt-feature=defmt",
    manifest: "device.ddsl"
);
pub const FUSB302B_I2C_ADDRESS: u8 = 0x22;

/// Convert BcLvl enum to comparable u8 value
fn bc_lvl_to_u8(lvl: BcLvl) -> u8 {
    match lvl {
        BcLvl::LessThan200MV => 0,
        BcLvl::Between200And660MV => 1,
        BcLvl::Between660And1230MV => 2,
        BcLvl::GreaterThan1230MV => 3,
    }
}

#[derive(Debug, Error)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum FusbError<I2cErr> {
    #[error("I2C error")]
    I2c(I2cErr),
    #[error("Data length exceeds internal buffer size for I2C transaction")]
    LenExceedsBuffer,
}

pub struct DeviceInterface<I2CBus> {
    i2c: I2CBus,
}

impl<I> DeviceInterface<I> {
    pub fn new(i2c: I) -> Self {
        Self { i2c }
    }
}

impl<I, E> RegisterInterfaceBase for DeviceInterface<I>
where
    I: I2c<Error = E>,
    E: core::fmt::Debug,
{
    type AddressType = u8;
    type Error = FusbError<E>;
}

impl<I, E> AsyncRegisterInterface for DeviceInterface<I>
where
    I: I2c<Error = E>,
    E: core::fmt::Debug,
{
    async fn read_register(
        &mut self,
        address: u8,
        data: &mut [u8],
        _metadata: &FieldsetMetadata,
    ) -> Result<(), Self::Error> {
        self.i2c
            .write_read(FUSB302B_I2C_ADDRESS, &[address], data)
            .await
            .map_err(FusbError::I2c)
    }

    async fn write_register(
        &mut self,
        address: u8,
        data: &mut [u8],
        _metadata: &FieldsetMetadata,
    ) -> Result<(), Self::Error> {
        let mut buffer = [0u8; 5];
        if (1 + data.len()) > buffer.len() {
            return Err(FusbError::LenExceedsBuffer);
        }
        buffer[0] = address;
        buffer[1..1 + data.len()].copy_from_slice(data);
        self.i2c
            .write(FUSB302B_I2C_ADDRESS, &buffer[..1 + data.len()])
            .await
            .map_err(FusbError::I2c)
    }
}

impl<I, E> BufferInterfaceBase for DeviceInterface<I>
where
    I: I2c<Error = E>,
    E: core::fmt::Debug,
{
    type AddressType = u8;
    type Error = FusbError<E>;
}

impl<I, E> AsyncBufferInterface for DeviceInterface<I>
where
    I: I2c<Error = E>,
    E: core::fmt::Debug,
{
    async fn write(&mut self, address: u8, buf: &[u8]) -> Result<usize, Self::Error> {
        let mut buffer = [0u8; 64];
        if (1 + buf.len()) > buffer.len() {
            return Err(FusbError::LenExceedsBuffer);
        }
        buffer[0] = address;
        buffer[1..1 + buf.len()].copy_from_slice(buf);
        self.i2c
            .write(FUSB302B_I2C_ADDRESS, &buffer[..1 + buf.len()])
            .await
            .map_err(FusbError::I2c)?;
        Ok(buf.len())
    }

    async fn read(&mut self, address: u8, buf: &mut [u8]) -> Result<usize, Self::Error> {
        self.i2c
            .write_read(FUSB302B_I2C_ADDRESS, &[address], buf)
            .await
            .map_err(FusbError::I2c)?;
        Ok(buf.len())
    }

    async fn flush(&mut self, _address: u8) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Trait for custom VBUS detection. Implement this when VBUS is not
/// connected to the FUSB302B (e.g. EPR voltages >21V where an external
/// ADC with voltage divider is used instead).
pub trait VbusDetect {
    /// Wait until VBUS is present.
    fn wait_for_vbus(&mut self) -> impl core::future::Future<Output = ()>;
}

/// No-op VbusDetect impl for `()`, used as default generic parameter.
impl VbusDetect for () {
    async fn wait_for_vbus(&mut self) {}
}

enum VbusSource<V> {
    /// Use FUSB302B's built-in STATUS0.VBUSOK register.
    Internal,
    /// Use a user-provided external detector.
    External(V),
}

#[derive(Default)]
struct Events {
    hard_reset: bool,
    tx_sent: bool,
    retry_fail: bool,
    hard_sent: bool,
    collision: bool,
}

/// Trait for waiting on the FUSB302B INT_N pin.
/// INT_N is open-drain, active-low: it asserts (goes LOW) when any unmasked
/// interrupt flag is set, and returns HIGH once all flags are cleared.
///
/// The default `()` implementation falls back to 1ms polling (no pin needed).
pub trait InterruptPin {
    /// Wait for an interrupt event. For a real GPIO pin this should wait
    /// until INT_N is low. For the `()` fallback this sleeps 1ms.
    fn wait_for_interrupt(&mut self) -> impl core::future::Future<Output = ()>;
}

/// Polling fallback: sleep 1ms between register reads (original behavior).
impl InterruptPin for () {
    async fn wait_for_interrupt(&mut self) {
        Timer::after_millis(1).await;
    }
}

/// Wrapper to use an `embedded_hal_async::digital::Wait` GPIO pin as an interrupt source.
/// The pin should be connected to the FUSB302B INT_N output with an external pull-up.
pub struct GpioInterrupt<P>(pub P);

impl<P: embedded_hal_async::digital::Wait> InterruptPin for GpioInterrupt<P> {
    async fn wait_for_interrupt(&mut self) {
        // wait_for_low returns immediately if already low (per embedded-hal-async spec),
        // which is correct for the level-triggered INT_N signal.
        let _ = self.0.wait_for_low().await;
    }
}

pub struct Fusb302b<I2CBus, E, V = (), I = ()>
where
    I2CBus: I2c<Error = E>,
    E: core::fmt::Debug,
{
    pub ll: FusbLowLevel<DeviceInterface<I2CBus>>,
    vbus_source: VbusSource<V>,
    int_pin: I,
    events: Events,
    _marker: core::marker::PhantomData<E>,
}

/// Detected CC pin orientation
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum CcPin {
    Cc1,
    Cc2,
}

impl<I2CBus, E> Fusb302b<I2CBus, E, (), ()>
where
    I2CBus: I2c<Error = E> + 'static,
    E: core::fmt::Debug,
{
    /// Initialize with built-in VBUS detection and polling (no interrupt pin).
    pub async fn init(i2c: I2CBus) -> Result<Self, FusbError<E>> {
        let mut driver = Self {
            ll: FusbLowLevel::new(DeviceInterface::new(i2c)),
            vbus_source: VbusSource::Internal,
            int_pin: (),
            events: Events::default(),
            _marker: core::marker::PhantomData,
        };

        driver.init_hardware().await?;
        Ok(driver)
    }
}

impl<I2CBus, E, I> Fusb302b<I2CBus, E, (), I>
where
    I2CBus: I2c<Error = E> + 'static,
    E: core::fmt::Debug,
    I: InterruptPin,
{
    /// Initialize with built-in VBUS detection and an interrupt pin.
    pub async fn init_with_interrupt_pin(i2c: I2CBus, int_pin: I) -> Result<Self, FusbError<E>> {
        let mut driver = Self {
            ll: FusbLowLevel::new(DeviceInterface::new(i2c)),
            vbus_source: VbusSource::Internal,
            int_pin,
            events: Events::default(),
            _marker: core::marker::PhantomData,
        };

        driver.init_hardware().await?;
        Ok(driver)
    }
}

impl<I2CBus, E, V> Fusb302b<I2CBus, E, V, ()>
where
    I2CBus: I2c<Error = E> + 'static,
    E: core::fmt::Debug,
    V: VbusDetect,
{
    /// Initialize with a custom VBUS detection strategy and polling (no interrupt pin).
    pub async fn init_with_vbus_detect(i2c: I2CBus, vbus_detect: V) -> Result<Self, FusbError<E>> {
        let mut driver = Self {
            ll: FusbLowLevel::new(DeviceInterface::new(i2c)),
            vbus_source: VbusSource::External(vbus_detect),
            int_pin: (),
            events: Events::default(),
            _marker: core::marker::PhantomData,
        };

        driver.init_hardware().await?;
        Ok(driver)
    }
}

impl<I2CBus, E, V, I> Fusb302b<I2CBus, E, V, I>
where
    I2CBus: I2c<Error = E> + 'static,
    E: core::fmt::Debug,
    V: VbusDetect,
    I: InterruptPin,
{
    /// Initialize with both a custom VBUS detection strategy and an interrupt pin.
    pub async fn init_with_vbus_and_interrupt(
        i2c: I2CBus,
        vbus_detect: V,
        int_pin: I,
    ) -> Result<Self, FusbError<E>> {
        let mut driver = Self {
            ll: FusbLowLevel::new(DeviceInterface::new(i2c)),
            vbus_source: VbusSource::External(vbus_detect),
            int_pin,
            events: Events::default(),
            _marker: core::marker::PhantomData,
        };

        driver.init_hardware().await?;
        Ok(driver)
    }
}

impl<I2CBus, E, V, I> Fusb302b<I2CBus, E, V, I>
where
    I2CBus: I2c<Error = E> + 'static,
    E: core::fmt::Debug,
{
    /// Shared hardware initialization sequence.
    async fn init_hardware(&mut self) -> Result<(), FusbError<E>> {
        // Fully reset the FUSB302B
        self.ll.reset().write_async(|r| r.set_sw_res(true)).await?;
        Timer::after_millis(10).await;

        // Verify device is responding
        let device_id = self.ll.device_id().read_async().await?;
        // Check that we get a valid known version (A, B, or C)
        match device_id.version_id() {
            Fusb302Version::VersionA | Fusb302Version::VersionB | Fusb302Version::VersionC => {}
            Fusb302Version::UnknownOrFutureVersion(_) => {
                return Err(FusbError::LenExceedsBuffer); // TODO: add proper error variant
            }
        }

        // Turn on all power
        self.ll
            .power()
            .write_async(|r| {
                r.set_pwr_0_bandgap_and_wake_enable(true);
                r.set_pwr_1_receiver_and_measure_refs_enable(true);
                r.set_pwr_2_measure_block_power_enable(true);
                r.set_pwr_3_internal_oscillator_enable(true);
            })
            .await?;

        // Set interrupt masks to 0 (all interrupts enabled)
        self.ll.mask().write_async(|r| *r = Mask::default()).await?;
        self.ll
            .maska()
            .write_async(|r| *r = Maska::default())
            .await?;
        self.ll
            .maskb()
            .write_async(|r| *r = Maskb::default())
            .await?;

        // Unmask interrupts
        self.ll
            .control_0()
            .write_async(|r| r.set_int_mask(false))
            .await?;

        // Configure hardware auto-retry: 2 retries per USB PD spec (nRetryCount = 2)
        self.ll
            .control_3()
            .write_async(|r| {
                r.set_auto_retry(true);
                r.set_n_retries(RetryCount::TwoRetries);
                r.set_auto_softreset(false); // Let policy engine handle
                r.set_auto_hardreset(false); // Let policy engine handle
            })
            .await?;

        // Flush the RX buffer
        self.ll
            .control_1()
            .write_async(|r| r.set_rx_flush(true))
            .await?;

        // Detect and select CC line
        self.detect_cc_pin().await?;

        // Reset PD logic
        self.ll
            .reset()
            .write_async(|r| r.set_pd_reset(true))
            .await?;

        // From this point the peer may receive GoodCRC and start its response
        // timer. Never reset/flush RX after enabling automatic acknowledgements.
        self.ll
            .switches_1()
            .modify_async(|r| r.set_auto_crc(true))
            .await?;

        Ok(())
    }

    /// Detect which CC pin is connected and configure switches accordingly
    async fn detect_cc_pin(&mut self) -> Result<CcPin, FusbError<E>> {
        // Measure CC1: PDWN1|PDWN2|MEAS_CC1
        self.ll
            .switches_0()
            .write_async(|r| {
                r.set_pdwn_1(true);
                r.set_pdwn_2(true);
                r.set_meas_cc_1(true);
                r.set_meas_cc_2(false);
            })
            .await?;

        Timer::after_millis(10).await;

        let cc1 = bc_lvl_to_u8(self.ll.status_0().read_async().await?.bc_lvl());

        // Measure CC2: PDWN1|PDWN2|MEAS_CC2
        self.ll
            .switches_0()
            .write_async(|r| {
                r.set_pdwn_1(true);
                r.set_pdwn_2(true);
                r.set_meas_cc_1(false);
                r.set_meas_cc_2(true);
            })
            .await?;

        Timer::after_millis(10).await;

        let cc2 = bc_lvl_to_u8(self.ll.status_0().read_async().await?.bc_lvl());

        // Select the CC line with higher voltage (indicates connection)
        let selected_cc = if cc1 > cc2 { CcPin::Cc1 } else { CcPin::Cc2 };

        // Configure switches for the selected CC line
        match selected_cc {
            CcPin::Cc1 => {
                // Select TX on CC1; enable AUTO_CRC after the final PD reset.
                self.ll
                    .switches_1()
                    .write_async(|r| {
                        r.set_txcc_1(true);
                        r.set_txcc_2(false);
                        r.set_auto_crc(false);
                    })
                    .await?;
                // Measure CC1
                self.ll
                    .switches_0()
                    .write_async(|r| {
                        r.set_pdwn_1(true);
                        r.set_pdwn_2(true);
                        r.set_meas_cc_1(true);
                        r.set_meas_cc_2(false);
                    })
                    .await?;
            }
            CcPin::Cc2 => {
                // Select TX on CC2; enable AUTO_CRC after the final PD reset.
                self.ll
                    .switches_1()
                    .write_async(|r| {
                        r.set_txcc_1(false);
                        r.set_txcc_2(true);
                        r.set_auto_crc(false);
                    })
                    .await?;
                // Measure CC2
                self.ll
                    .switches_0()
                    .write_async(|r| {
                        r.set_pdwn_1(true);
                        r.set_pdwn_2(true);
                        r.set_meas_cc_1(false);
                        r.set_meas_cc_2(true);
                    })
                    .await?;
            }
        }

        Ok(selected_cc)
    }

    pub async fn get_device_info(&mut self) -> Result<DeviceId, FusbError<E>> {
        self.ll.device_id().read_async().await
    }

    // All three interrupt registers are read-to-clear. Retain events needed by
    // another operation even if a future is cancelled between I2C transactions.
    async fn read_events(&mut self) -> Result<Status1, FusbError<E>> {
        // Like IronOS, use one burst, not separate transactions for each IRQ.
        // I_GCRCSENT must be cleared too, otherwise INT_N stays low forever.
        let mut status = [0; 7];
        self.ll.status_snapshot().read_async(&mut status).await?;
        let a = status[2];
        self.events.hard_reset |= a & 1 != 0;
        self.events.tx_sent |= a & 4 != 0;
        self.events.retry_fail |= a & 0x10 != 0;
        self.events.hard_sent |= a & 8 != 0;
        self.events.collision |= status[6] & 2 != 0;
        Ok(Status1::from([status[5]]))
    }

    async fn reset_fifos(&mut self) -> Result<(), FusbError<E>> {
        self.ll
            .control_0()
            .modify_async(|r| r.set_tx_flush(true))
            .await?;
        self.ll
            .control_1()
            .modify_async(|r| r.set_rx_flush(true))
            .await?;
        self.ll
            .reset()
            .write_async(|r| r.set_pd_reset(true))
            .await?;
        self.events = Events::default();
        Ok(())
    }
}

impl<I2CBus, E, V, I> SinkDriver for Fusb302b<I2CBus, E, V, I>
where
    I2CBus: I2c<Error = E> + 'static,
    E: core::fmt::Debug,
    V: VbusDetect,
    I: InterruptPin,
{
    const HAS_AUTO_GOOD_CRC: bool = true;
    const HAS_AUTO_RETRY: bool = true;

    async fn wait_for_vbus(&mut self) {
        match &mut self.vbus_source {
            VbusSource::Internal => {
                // Poll STATUS0.VBUSOK (R-only, bit 7) until VBUS is above ~4.0V.
                loop {
                    if let Ok(status0) = self.ll.status_0().read_async().await
                        && status0.vbusok()
                    {
                        return;
                    }
                    // Drain every unmasked source before waiting for INT_N.
                    let _ = self.read_events().await;
                    self.int_pin.wait_for_interrupt().await;
                }
            }
            VbusSource::External(v) => v.wait_for_vbus().await,
        }
    }

    async fn transmit_hard_reset(&mut self) -> Result<(), DriverTxError> {
        self.reset_fifos()
            .await
            .map_err(|_| DriverTxError::Discarded)?;
        self.ll
            .control_3()
            .modify_async(|r| r.set_send_hard_reset(true))
            .await
            .map_err(|_| DriverTxError::Discarded)?;

        let deadline = Instant::now() + Duration::from_millis(5);
        loop {
            self.read_events()
                .await
                .map_err(|_| DriverTxError::Discarded)?;
            if self.events.hard_reset {
                return Err(DriverTxError::HardReset);
            }
            if core::mem::take(&mut self.events.hard_sent) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(DriverTxError::Discarded);
            }
            let _ = with_deadline(deadline, self.int_pin.wait_for_interrupt()).await;
        }
    }

    async fn transmit(&mut self, data: &[u8]) -> Result<(), DriverTxError> {
        // A standard PD frame is a two-byte header plus at most seven PDOs.
        if data.len() < 2 || data.len() > 30 {
            return Err(DriverTxError::Discarded);
        }
        self.read_events()
            .await
            .map_err(|_| DriverTxError::Discarded)?;
        if self.events.hard_reset {
            self.reset_fifos()
                .await
                .map_err(|_| DriverTxError::Discarded)?;
            return Err(DriverTxError::HardReset);
        }
        // Completion from a previous cancelled/failed transmission is stale.
        self.events.tx_sent = false;
        self.events.retry_fail = false;
        self.events.collision = false;
        self.ll
            .control_0()
            .modify_async(|r| r.set_tx_flush(true))
            .await
            .map_err(|_| DriverTxError::Discarded)?;
        let fifo_result = async {
            let mut fifo_buffer = [0u8; 40];
            let mut pos = 0;
            let packet_byte_count = data.len();
            fifo_buffer[pos..pos + 5].copy_from_slice(&[
                token::SOP1,
                token::SOP1,
                token::SOP1,
                token::SOP2,
                token::PACK_SYM | (packet_byte_count as u8),
            ]);
            pos += 5;
            fifo_buffer[pos..pos + data.len()].copy_from_slice(data);
            pos += data.len();
            fifo_buffer[pos..pos + 4].copy_from_slice(&[
                token::JAM_CRC,
                token::EOP,
                token::TX_OFF,
                token::TX_ON,
            ]);
            pos += 4;
            self.ll.fifo().write_all_async(&fifo_buffer[..pos]).await
        }
        .await;

        fifo_result.map_err(|_| DriverTxError::Discarded)?;

        // With hardware auto-retry (up to 3 attempts), we need more time than the original 5ms
        let deadline = Instant::now() + Duration::from_millis(15);
        let mut tx_result = Err(DriverTxError::Discarded);

        loop {
            self.read_events()
                .await
                .map_err(|_| DriverTxError::Discarded)?;
            if self.events.hard_reset {
                self.reset_fifos()
                    .await
                    .map_err(|_| DriverTxError::Discarded)?;
                tx_result = Err(DriverTxError::HardReset);
                break;
            }
            if core::mem::take(&mut self.events.tx_sent) {
                tx_result = Ok(());
                break;
            }
            if core::mem::take(&mut self.events.retry_fail) {
                // Hardware auto-retry exhausted all attempts without receiving GoodCRC
                tx_result = Err(DriverTxError::Discarded);
                break;
            }
            if core::mem::take(&mut self.events.collision) {
                tx_result = Err(DriverTxError::Discarded);
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            let _ = with_deadline(deadline, self.int_pin.wait_for_interrupt()).await;
        }

        // Initialization powers the PHY for an active PD session. Keep it in
        // that state: toggling POWER around every packet adds four I2C
        // transactions to timing-critical request/response exchanges.
        tx_result
    }

    async fn receive(&mut self, buffer: &mut [u8]) -> Result<usize, DriverRxError> {
        if buffer.len() < 2 {
            return Err(DriverRxError::Discarded);
        }
        let deadline = Instant::now() + Duration::from_millis(20);
        loop {
            let status1 = self
                .read_events()
                .await
                .map_err(|_| DriverRxError::Discarded)?;
            if self.events.hard_reset {
                self.reset_fifos()
                    .await
                    .map_err(|_| DriverRxError::Discarded)?;
                return Err(DriverRxError::HardReset);
            }
            // Use RX_EMPTY from STATUS1 (R-only) instead of I_CRC_CHK from
            // INTERRUPT (R/C). The INTERRUPT register is read-cleared, and
            // transmit() reads it to check I_COLLISION — which clears I_CRC_CHK
            // as a side effect, causing a race condition.
            if !status1.rx_empty() {
                let length = self.read_frame(buffer).await?;
                let header = u16::from_le_bytes([buffer[0], buffer[1]]);
                // AUTO_RETRY already consumed this acknowledgement logically.
                // FUSB302 still puts it in RX FIFO. Never deliver it to the PE:
                // Ready would reply NotSupported, creating an endless exchange.
                if header & 0x801f == 1 && length == 2 {
                    if Instant::now() >= deadline {
                        return Err(DriverRxError::Discarded);
                    }
                    continue;
                }
                return Ok(length);
            }
            if Instant::now() >= deadline {
                return Err(DriverRxError::Discarded);
            }
            let _ = with_deadline(deadline, self.int_pin.wait_for_interrupt()).await;
        }
    }
}

impl<I2CBus, E, V, I> Fusb302b<I2CBus, E, V, I>
where
    I2CBus: I2c<Error = E> + 'static,
    E: core::fmt::Debug,
{
    async fn read_frame(&mut self, buffer: &mut [u8]) -> Result<usize, DriverRxError> {
        // Every complete frame has at least token + header + CRC (7 bytes).
        // Read that minimum together so control packets, including the
        // hardware retry engine's GoodCRC, need only one FIFO transaction.
        let mut prefix = [0u8; 7];
        self.ll
            .fifo()
            .read_async(&mut prefix)
            .await
            .map_err(|_| DriverRxError::Discarded)?;

        // Check if the received byte is a valid Start-of-Packet token.
        if (prefix[0] & token::SOP_MASK) != token::SOP_PATTERN {
            self.ll
                .control_1()
                .modify_async(|r| r.set_rx_flush(true))
                .await
                .ok();
            return Err(DriverRxError::Discarded);
        }

        // The I2C buffer interface always fills the whole slice, so a single
        // read is an exact read here.
        let header_buf = [prefix[1], prefix[2]];
        let header = u16::from_le_bytes(header_buf);
        let num_data_objects = ((header >> 12) & 0x7) as usize;
        let payload_len = num_data_objects * 4;
        let total_len = 2 + payload_len;

        if total_len > buffer.len() {
            self.ll
                .control_1()
                .modify_async(|r| r.set_rx_flush(true))
                .await
                .ok();
            return Err(DriverRxError::Discarded);
        }

        buffer[0..2].copy_from_slice(&header_buf);
        if payload_len != 0 {
            buffer[2..6].copy_from_slice(&prefix[3..7]);
            // The first four payload bytes were part of the minimum read.
            // Remaining payload + CRC has exactly payload_len bytes. Never
            // read beyond the frame into a following queued packet.
            let mut tail = [0u8; 28];
            self.ll
                .fifo()
                .read_async(&mut tail[..payload_len])
                .await
                .map_err(|_| DriverRxError::Discarded)?;
            buffer[6..total_len].copy_from_slice(&tail[..payload_len - 4]);
        }

        Ok(total_len)
    }
}
