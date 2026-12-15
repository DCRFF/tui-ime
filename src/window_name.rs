//! tmux 兼容的窗口名归一化（移植自 tmux 3.5a names.c:parse_window_name）。

/// 按 tmux `parse_window_name` 规则归一化程序名；空串或仅空白返回 None。
pub fn parse_window_name(input: &str) -> Option<String> {
    let mut name = input;

    // 首字符为 '"' 时跳过，并截断到下一个 '"'
    if let Some(rest) = name.strip_prefix('"') {
        name = rest;
    }
    if let Some(i) = name.find('"') {
        name = &name[..i];
    }
    // 剥掉 "exec " 前缀
    if let Some(rest) = name.strip_prefix("exec ") {
        name = rest;
    }
    // 跳过前导空格与 '-'
    name = name.trim_start_matches(|c| c == ' ' || c == '-');
    // 截断到第一个空格
    if let Some(i) = name.find(' ') {
        name = &name[..i];
    }
    // 去掉尾部非 alnum/非 punct 字符（对齐 C locale isalnum/ispunct）
    while let Some(c) = name.chars().last() {
        if c.is_ascii_alphanumeric() || c.is_ascii_punctuation() {
            break;
        }
        name = &name[..name.len() - c.len_utf8()];
    }
    // 绝对路径取 basename（保留 "/" 本身）
    if name.starts_with('/') {
        let trimmed = name.trim_end_matches('/');
        if let Some(base) = trimmed.rsplit('/').next() {
            if !base.is_empty() {
                name = base;
            }
        }
    }

    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::parse_window_name;

    #[test]
    fn matches_tmux_parse_window_name() {
        assert_eq!(parse_window_name("zsh").as_deref(), Some("zsh"));
        assert_eq!(parse_window_name("\"vim\"").as_deref(), Some("vim"));
        assert_eq!(parse_window_name("exec nvim").as_deref(), Some("nvim"));
        assert_eq!(parse_window_name("/usr/bin/nvim").as_deref(), Some("nvim"));
        assert_eq!(
            parse_window_name("/usr/bin/python3 script.py").as_deref(),
            Some("python3")
        );
        assert_eq!(parse_window_name("  -/bin/login").as_deref(), Some("login"));
        assert_eq!(parse_window_name("vim\x07").as_deref(), Some("vim"));
        assert_eq!(parse_window_name("vim!!!").as_deref(), Some("vim!!!"));
        assert_eq!(parse_window_name("/usr/bin/foo/").as_deref(), Some("foo"));
        assert_eq!(parse_window_name("").as_deref(), None);
        assert_eq!(parse_window_name("   ").as_deref(), None);
    }
}
