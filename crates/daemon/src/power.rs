//! KDE PowerDevil (brightness) and UPower (AC/battery state), both over
//! D-Bus, no root required.

use anyhow::{Context, Result};
use zbus::blocking::Connection;
use zbus::zvariant::OwnedObjectPath;

pub struct PowerDevil {
    conn: Connection,
}

impl PowerDevil {
    pub fn connect() -> Result<Self> {
        Ok(Self {
            conn: Connection::session().context("connecting to session bus")?,
        })
    }

    fn proxy(&self) -> Result<zbus::blocking::Proxy<'_>> {
        Ok(zbus::blocking::Proxy::new(
            &self.conn,
            "org.kde.Solid.PowerManagement",
            "/org/kde/Solid/PowerManagement/Actions/BrightnessControl",
            "org.kde.Solid.PowerManagement.Actions.BrightnessControl",
        )?)
    }

    pub fn max_brightness(&self) -> Result<i32> {
        Ok(self.proxy()?.call("brightnessMax", &())?)
    }

    pub fn brightness(&self) -> Result<i32> {
        Ok(self.proxy()?.call("brightness", &())?)
    }

    pub fn set_brightness(&self, value: i32) -> Result<()> {
        self.proxy()?
            .call::<_, _, ()>("setBrightnessSilent", &(value,))?;
        Ok(())
    }
}

pub struct Power {
    conn: Connection,
}

#[derive(Debug, Clone, Copy)]
pub struct BatteryStatus {
    pub on_battery: bool,
    pub percentage: f64,
}

impl Power {
    pub fn connect() -> Result<Self> {
        Ok(Self {
            conn: Connection::system().context("connecting to system bus")?,
        })
    }

    fn root_proxy(&self) -> Result<zbus::blocking::Proxy<'_>> {
        Ok(zbus::blocking::Proxy::new(
            &self.conn,
            "org.freedesktop.UPower",
            "/org/freedesktop/UPower",
            "org.freedesktop.UPower",
        )?)
    }

    fn battery_device_path(&self) -> Result<Option<OwnedObjectPath>> {
        let root = self.root_proxy()?;
        let paths: Vec<OwnedObjectPath> = root.call("EnumerateDevices", &())?;
        for p in paths {
            let kind: u32 = {
                let dp = zbus::blocking::Proxy::new(
                    &self.conn,
                    "org.freedesktop.UPower",
                    p.as_str(),
                    "org.freedesktop.UPower.Device",
                )?;
                dp.get_property("Type").unwrap_or(0)
            };
            if kind == 2 {
                // 2 == Battery, per UPower's Device.Type enum
                return Ok(Some(p));
            }
        }
        Ok(None)
    }

    pub fn status(&self) -> Result<BatteryStatus> {
        let on_battery: bool = self.root_proxy()?.get_property("OnBattery").unwrap_or(false);
        let percentage = match self.battery_device_path()? {
            Some(p) => {
                let dp = zbus::blocking::Proxy::new(
                    &self.conn,
                    "org.freedesktop.UPower",
                    p.as_str(),
                    "org.freedesktop.UPower.Device",
                )?;
                dp.get_property::<f64>("Percentage").unwrap_or(100.0)
            }
            None => 100.0, // no battery (desktop, or couldn't find one): never a battery constraint
        };
        Ok(BatteryStatus {
            on_battery,
            percentage,
        })
    }
}
