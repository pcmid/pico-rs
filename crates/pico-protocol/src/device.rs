//! PICO 头显机型代号/产品型号到友好显示名称的纯函数映射。

/// 将握手报文中的原始设备代号或产品型号映射为面向用户的友好头显名称。
///
/// 规则（严格按具体代号与产品型号优先于通用系列名的顺序匹配，大小写不敏感）：
/// - 输入经 `trim()` 后为空字符串时，返回 `"PICO 头显"`；
/// - 命中已知 PICO 机型代号、型号码或系列名时，返回标准产品名称；
/// - 其余未知非空名称保留 `trim()` 后的原始字符串。
pub fn friendly_headset_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "PICO Headset".to_owned();
    }

    let lower = trimmed.to_ascii_lowercase();

    if lower.contains("swan") || lower.contains("b3110") || lower.contains("space pro") {
        return "PICO Space Pro".to_owned();
    }
    if lower.contains("4 ultra enterprise") || lower.contains("a9410") {
        return "PICO 4 Ultra Enterprise".to_owned();
    }
    if lower.contains("4 ultra")
        || lower.contains("sparrow")
        || lower.contains("a9210")
        || lower == "p4u"
    {
        return "PICO 4 Ultra".to_owned();
    }
    if lower.contains("4 pro") || lower.contains("phoenix") || lower.contains("a8e50") {
        return "PICO 4 Pro".to_owned();
    }
    if lower.contains("4 enterprise") || lower.contains("a8g10") {
        return "PICO 4 Enterprise".to_owned();
    }
    if lower.contains("pico 4")
        || lower.contains("pico4")
        || lower.contains("a8110")
        || lower.contains("a8150")
    {
        return "PICO 4".to_owned();
    }
    if lower.contains("neo 3 pro") || lower.contains("neo3 pro") || lower.contains("a7h20") {
        return "PICO Neo 3 Pro".to_owned();
    }
    if lower.contains("neo3") || lower.contains("neo 3") || lower.contains("a7h10") {
        return "PICO Neo 3".to_owned();
    }
    if lower.contains("neo2") || lower.contains("neo 2") || lower.contains("a7b10") {
        return "PICO Neo 2".to_owned();
    }
    if lower.contains("pico g3") || lower.contains("a7q10") || lower == "g3" {
        return "PICO G3".to_owned();
    }

    trimmed.to_owned()
}

#[cfg(test)]
mod tests {
    use super::friendly_headset_name;

    #[test]
    fn maps_empty_and_whitespace_to_default_label() {
        assert_eq!(friendly_headset_name(""), "PICO Headset");
        assert_eq!(friendly_headset_name("   \t\n "), "PICO Headset");
    }

    #[test]
    fn maps_specific_codenames_and_model_numbers_before_generic_series() {
        // PICO Space Pro (确保 B3110 不会被误判为 Neo 3)
        assert_eq!(friendly_headset_name("swan"), "PICO Space Pro");
        assert_eq!(friendly_headset_name(" SWAN "), "PICO Space Pro");
        assert_eq!(friendly_headset_name("B3110"), "PICO Space Pro");
        assert_eq!(friendly_headset_name("PICO Space Pro"), "PICO Space Pro");

        // PICO 4 Ultra Enterprise 必须优先于 PICO 4 Ultra / PICO 4 Enterprise / PICO 4
        assert_eq!(
            friendly_headset_name("PICO 4 Ultra Enterprise"),
            "PICO 4 Ultra Enterprise"
        );
        assert_eq!(friendly_headset_name("a9410"), "PICO 4 Ultra Enterprise");

        // PICO 4 Ultra
        assert_eq!(friendly_headset_name("PICO 4 Ultra"), "PICO 4 Ultra");
        assert_eq!(friendly_headset_name("A9210"), "PICO 4 Ultra");
        assert_eq!(friendly_headset_name("p4u"), "PICO 4 Ultra");
        assert_eq!(friendly_headset_name(" P4U "), "PICO 4 Ultra");

        // PICO 4 Pro
        assert_eq!(friendly_headset_name("PICO 4 Pro"), "PICO 4 Pro");
        assert_eq!(friendly_headset_name("phoenix"), "PICO 4 Pro");
        assert_eq!(friendly_headset_name("A8E50"), "PICO 4 Pro");

        // PICO 4 Enterprise
        assert_eq!(
            friendly_headset_name("PICO 4 Enterprise"),
            "PICO 4 Enterprise"
        );
        assert_eq!(friendly_headset_name("A8G10"), "PICO 4 Enterprise");

        // PICO 4
        assert_eq!(friendly_headset_name("PICO 4"), "PICO 4");
        assert_eq!(friendly_headset_name("pico4"), "PICO 4");
        assert_eq!(friendly_headset_name("A8110"), "PICO 4");
        assert_eq!(friendly_headset_name("a8150"), "PICO 4");

        // PICO Neo 3 Pro 必须优先于 PICO Neo 3
        assert_eq!(friendly_headset_name("PICO Neo 3 Pro"), "PICO Neo 3 Pro");
        assert_eq!(friendly_headset_name("neo3 pro"), "PICO Neo 3 Pro");
        assert_eq!(friendly_headset_name("A7H20"), "PICO Neo 3 Pro");

        // PICO Neo 3
        assert_eq!(friendly_headset_name("Neo3"), "PICO Neo 3");
        assert_eq!(friendly_headset_name("PICO Neo 3"), "PICO Neo 3");
        assert_eq!(friendly_headset_name("A7H10"), "PICO Neo 3");

        // PICO Neo 2
        assert_eq!(friendly_headset_name("neo2"), "PICO Neo 2");
        assert_eq!(friendly_headset_name("PICO Neo 2"), "PICO Neo 2");
        assert_eq!(friendly_headset_name("A7B10"), "PICO Neo 2");

        // PICO G3
        assert_eq!(friendly_headset_name("PICO G3"), "PICO G3");
        assert_eq!(friendly_headset_name("A7Q10"), "PICO G3");
        assert_eq!(friendly_headset_name("g3"), "PICO G3");
        assert_eq!(friendly_headset_name("G3"), "PICO G3");
    }

    #[test]
    fn preserves_unknown_non_empty_names_trimmed() {
        assert_eq!(
            friendly_headset_name("  DevPrototype-01  "),
            "DevPrototype-01"
        );
        assert_eq!(friendly_headset_name("g3000"), "g3000");
        assert_eq!(friendly_headset_name("p4u_custom"), "p4u_custom");
    }
}
