use std::io::IsTerminal;

/// Returns true when stdout is attached to an interactive terminal.
pub fn stdout_is_tty() -> bool {
    std::io::stdout().is_terminal()
}

/// Format a table for interactive terminals (aligned columns + header row).
pub fn format_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() && cell.len() > widths[i] {
                widths[i] = cell.len();
            }
        }
    }

    let format_row = |cells: &[String]| -> String {
        let mut line = String::new();
        for (i, cell) in cells.iter().enumerate() {
            if i > 0 {
                line.push_str("  ");
            }
            if i + 1 == cells.len() {
                line.push_str(cell);
            } else {
                line.push_str(&format!("{cell:<width$}", width = widths[i]));
            }
        }
        line
    };

    let mut out = String::new();
    let header_cells: Vec<String> = headers.iter().map(|s| (*s).to_string()).collect();
    out.push_str(&format_row(&header_cells));
    out.push('\n');
    for row in rows {
        out.push_str(&format_row(row));
        out.push('\n');
    }
    out
}

/// Format rows compactly for piped (non-TTY) stdout: no padding, no header banner.
///
/// The first column is emitted bare as the row identifier; subsequent non-empty,
/// non-`"-"` columns are emitted as `lowercase_header=value` separated by single spaces.
pub fn format_compact_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut out = String::new();
    for row in rows {
        let Some(first) = row.first() else {
            continue;
        };
        out.push_str(first);
        for (i, cell) in row.iter().enumerate().skip(1) {
            if cell.is_empty() || cell == "-" {
                continue;
            }
            let key = headers
                .get(i)
                .map(|h| h.to_ascii_lowercase())
                .unwrap_or_else(|| format!("c{i}"));
            out.push(' ');
            out.push_str(&key);
            out.push('=');
            out.push_str(cell);
        }
        out.push('\n');
    }
    out
}

/// Format table output for TTY or piped stdout.
pub fn format_table_auto(headers: &[&str], rows: &[Vec<String>], is_tty: bool) -> String {
    if is_tty {
        format_table(headers, rows)
    } else {
        format_compact_table(headers, rows)
    }
}

/// Format `fleet doctor` output for TTY or piped stdout.
pub fn format_doctor_output(order: &[String], alerts: &[String], is_tty: bool) -> String {
    if alerts.is_empty() {
        if is_tty {
            let mut out = String::new();
            for host_name in order {
                out.push_str(host_name);
                out.push_str(": OK\n");
            }
            return out;
        }
        return format!("ok hosts={}\n", order.join(","));
    }

    if is_tty {
        let mut out = format!("{} issue(s) found:\n", alerts.len());
        for alert in alerts {
            out.push_str("  - ");
            out.push_str(alert);
            out.push('\n');
        }
        out.push_str("Next: fleet guide doctor\n");
        out
    } else {
        let mut out = String::new();
        for alert in alerts {
            out.push_str("issue: ");
            out.push_str(alert);
            out.push('\n');
        }
        out.push_str("next: fleet guide doctor\n");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_table_omits_header_padding_and_dashes() {
        let headers = ["HOST", "REV", "PI", "DEADBOLT", "DRIFT", "AGE"];
        let rows = vec![
            vec![
                "host-a".into(),
                "abc123".into(),
                "0.50.0".into(),
                "-".into(),
                "ok".into(),
                "4s".into(),
            ],
            vec![
                "host-b".into(),
                "def456".into(),
                "-".into(),
                "unlocked".into(),
                "pi".into(),
                "12s".into(),
            ],
        ];

        let compact = format_table_auto(&headers, &rows, false);
        assert_eq!(
            compact,
            "host-a rev=abc123 pi=0.50.0 drift=ok age=4s\n\
             host-b rev=def456 deadbolt=unlocked drift=pi age=12s\n"
        );
        assert!(!compact.contains("HOST"));
        assert!(!compact.contains("  "));

        let tty = format_table_auto(&headers, &rows, true);
        assert!(tty.starts_with("HOST"));
        assert!(tty.contains("  "));
    }

    #[test]
    fn doctor_output_tty_vs_piped() {
        let hosts = vec!["host-a".to_string(), "host-b".to_string()];
        assert_eq!(
            format_doctor_output(&hosts, &[], true),
            "host-a: OK\nhost-b: OK\n"
        );
        assert_eq!(
            format_doctor_output(&hosts, &[], false),
            "ok hosts=host-a,host-b\n"
        );

        let alerts = vec!["host-a: drift on pi".to_string()];
        let tty = format_doctor_output(&hosts, &alerts, true);
        assert!(tty.contains("1 issue(s) found:"));
        assert!(tty.contains("  - host-a: drift on pi"));
        assert!(tty.contains("Next: fleet guide doctor"));

        let piped = format_doctor_output(&hosts, &alerts, false);
        assert_eq!(piped, "issue: host-a: drift on pi\nnext: fleet guide doctor\n");
    }
}
