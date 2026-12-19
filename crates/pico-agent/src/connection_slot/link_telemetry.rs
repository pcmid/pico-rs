use pico_protocol::messages::DesktopStreamingHmdEvent;

/// 从头显 `DesktopStreamingHmdEvent` 解析出的无线/有线链路遥测信息。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HmdLinkTelemetry {
    pub wired_bandwidth: Option<String>,
    pub wifi_band: Option<String>,
    pub wifi_channel: Option<String>,
    pub wifi_link_speed: Option<String>,
    pub wifi_rssi_dbm: Option<i32>,
    pub wifi_rssi_raw: Option<String>,
}

fn is_meaningless_telemetry_token(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "0" | "-1" | "none" | "null" | "unknown" | "n/a" | "na" | "--"
    )
}

fn format_wifi_band(raw_freq: &str) -> Option<String> {
    let trimmed = raw_freq.trim();
    if is_meaningless_telemetry_token(trimmed) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let numeric_part = lower.trim_end_matches("mhz").trim_end_matches("ghz").trim();
    if lower.ends_with("ghz") || lower.ends_with('g') {
        let g = lower.trim_end_matches("ghz").trim_end_matches('g').trim();
        if g == "2.4" {
            return Some("2.4 GHz".to_owned());
        }
        if g == "5" || g == "5.0" {
            return Some("5 GHz".to_owned());
        }
        if g == "6" || g == "6.0" {
            return Some("6 GHz".to_owned());
        }
    }
    if let Ok(mhz) = numeric_part.parse::<u32>() {
        return match mhz {
            2400..=2500 => Some("2.4 GHz".to_owned()),
            4900..=5900 => Some("5 GHz".to_owned()),
            5925..=7125 => Some("6 GHz".to_owned()),
            0 => None,
            other => Some(format!("{other} MHz")),
        };
    }
    Some(trimmed.to_owned())
}

fn format_wifi_link_speed(raw_speed: &str) -> Option<String> {
    let trimmed = raw_speed.trim();
    if is_meaningless_telemetry_token(trimmed) {
        return None;
    }
    if let Ok(mbps) = trimmed.parse::<u32>() {
        return (mbps > 0).then(|| format!("{mbps} Mbps"));
    }
    if let Ok(mbps_f) = trimmed.parse::<f32>()
        && mbps_f.is_finite()
        && mbps_f > 0.0
    {
        return Some(format!("{:.0} Mbps", mbps_f.round()));
    }
    Some(trimmed.to_owned())
}

fn parse_wifi_rssi(raw_rssi: &str) -> (Option<i32>, Option<String>) {
    let trimmed = raw_rssi.trim();
    if is_meaningless_telemetry_token(trimmed) {
        return (None, None);
    }
    let lower = trimmed.to_ascii_lowercase();
    let num_str = lower.trim_end_matches("dbm").trim();
    if let Ok(dbm) = num_str.parse::<i32>() {
        // Android WifiInfo 无效 RSSI 常为 -127 或 0；有效 Wi-Fi 信号范围通常为 -120..=-1 dBm
        if (-120..=-1).contains(&dbm) {
            return (Some(dbm), Some(format!("{dbm} dBm")));
        }
        return (None, None);
    }
    (None, Some(trimmed.to_owned()))
}

fn format_wired_bandwidth(usb_type: &str, usb_speed: &str) -> Option<String> {
    let t = (!is_meaningless_telemetry_token(usb_type)).then(|| usb_type.trim().to_owned());
    let s = (!is_meaningless_telemetry_token(usb_speed)).then(|| {
        let trimmed = usb_speed.trim();
        if let Ok(mbps) = trimmed.parse::<u32>() {
            if mbps >= 1000 && mbps.is_multiple_of(1000) {
                format!("{} Gbps", mbps / 1000)
            } else if mbps >= 1000 {
                format!("{:.1} Gbps", f64::from(mbps) / 1000.0)
            } else {
                format!("{mbps} Mbps")
            }
        } else {
            trimmed.to_owned()
        }
    });
    match (t, s) {
        (Some(kind), Some(speed)) => Some(format!("{kind} · {speed}")),
        (None, Some(speed)) => Some(speed),
        (Some(kind), None) => Some(kind),
        (None, None) => None,
    }
}

/// 解析头显上报的 `DesktopStreamingHmdEvent`（Wi-Fi 频段、信道、速率、RSSI 与 USB 有线带宽）。
pub fn parse_hmd_link_telemetry(ev: &DesktopStreamingHmdEvent) -> HmdLinkTelemetry {
    let wifi_band = format_wifi_band(&ev.wireless_frequency);
    let wifi_channel = (!is_meaningless_telemetry_token(&ev.wireless_channel))
        .then(|| ev.wireless_channel.trim().to_owned());
    let wifi_link_speed = format_wifi_link_speed(&ev.wireless_speed);
    let (wifi_rssi_dbm, wifi_rssi_raw) = parse_wifi_rssi(&ev.wireless_rssi);
    let wired_bandwidth = format_wired_bandwidth(&ev.usb_type, &ev.usb_speed);
    HmdLinkTelemetry {
        wired_bandwidth,
        wifi_band,
        wifi_channel,
        wifi_link_speed,
        wifi_rssi_dbm,
        wifi_rssi_raw,
    }
}
