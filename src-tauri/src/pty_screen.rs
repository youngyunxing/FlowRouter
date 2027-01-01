//! 零外部依赖的轻量 VT100/xterm 可见屏幕网格。
//!
//! 为什么需要它：`pty.rs` 原有的 32KB `pty_tail` 是原始字节到达顺序，去 ANSI 后直接拼接会出现：
//! 1) TUI 用 `\x1b[45G` 跳过屏幕上已有的 `c` 只重写 `ancel`，字节拼接变成 `esctoancel`（真实屏幕却是完整 `Esc to cancel`）；
//! 2) 光标定位重绘的历史行排在当前弹窗之后，导致 `rfind("doyouwanttoproceed")` 和 `❯` 空闲判断抓到旧文本。
//! 本网格按最终屏幕行列还原可见画面，供 `remote_hub` 权限弹窗硬门与僵尸 `input_required` 对账使用。
//! 只处理文本与定位/清屏/滚动相关控制序列，不解析颜色与图形属性，开销有界。

/// 网格行列上限（防止异常 resize 参数撑大内存）。
const MAX_COLS: usize = 400;
const MAX_ROWS: usize = 150;
const MIN_COLS: usize = 10;
const MIN_ROWS: usize = 5;
/// 未闭合 CSI/OSC 的最大缓存上限（防止畸形流永久挂起后续文本解析）。
const MAX_PENDING_BYTES: usize = 16 * 1024;
const MAX_OSC_BYTES: usize = 4096;

fn char_cell_width(ch: char) -> usize {
    let u = ch as u32;
    if u < 0x20 || (0x7f..0xa0).contains(&u) {
        return 0;
    }
    // 常见组合附加符号与零宽字符
    if (0x0300..=0x036f).contains(&u)
        || (0x1ab0..=0x1aff).contains(&u)
        || (0x1dc0..=0x1dff).contains(&u)
        || (0x20d0..=0x20ff).contains(&u)
        || (0xfe00..=0xfe0f).contains(&u)
        || (0xfe20..=0xfe2f).contains(&u)
        || (0x200b..=0x200f).contains(&u)
    {
        return 0;
    }
    if (0x1100..=0x115f).contains(&u)
        || (0x2329..=0x232a).contains(&u)
        || (0x2e80..=0x303e).contains(&u)
        || (0x3040..=0xa4cf).contains(&u)
        || (0xac00..=0xd7a3).contains(&u)
        || (0xf900..=0xfaff).contains(&u)
        || (0xfe30..=0xfe6f).contains(&u)
        || (0xff00..=0xff60).contains(&u)
        || (0xffe0..=0xffe6).contains(&u)
        || (0x1f300..=0x1faff).contains(&u)
        || (0x20000..=0x3fffd).contains(&u)
    {
        return 2;
    }
    1
}

#[derive(Clone)]
struct ScreenBuffer {
    cells: Vec<Vec<char>>,
    r: usize,
    c: usize,
    saved: Option<(usize, usize)>,
}

impl ScreenBuffer {
    fn blank(rows: usize, cols: usize) -> Self {
        Self {
            cells: vec![vec![' '; cols]; rows],
            r: 0,
            c: 0,
            saved: None,
        }
    }

    fn clear_range_in_row(&mut self, row: usize, start: usize, end_excl: usize, cols: usize) {
        if row >= self.cells.len() || start >= end_excl || start >= cols {
            return;
        }
        let s = start.min(cols);
        let e = end_excl.min(cols);
        // 清理与目标区间重叠的宽字符左右半格，避免半个汉字残留
        for probe in [s, e.saturating_sub(1)] {
            if probe >= cols {
                continue;
            }
            if self.cells[row][probe] == '\0' && probe > 0 {
                self.cells[row][probe - 1] = ' ';
                self.cells[row][probe] = ' ';
            } else if char_cell_width(self.cells[row][probe]) == 2 && probe + 1 < cols {
                self.cells[row][probe + 1] = ' ';
            }
        }
        for x in s..e {
            self.cells[row][x] = ' ';
        }
    }

    fn clear_row_all(&mut self, row: usize, cols: usize) {
        self.clear_range_in_row(row, 0, cols, cols);
    }
}

pub(crate) struct PtyScreenGrid {
    cols: usize,
    rows: usize,
    main: ScreenBuffer,
    alt: Option<ScreenBuffer>,
    pending: Vec<u8>,
}

impl Default for PtyScreenGrid {
    fn default() -> Self {
        Self::new(220, 50)
    }
}

impl PtyScreenGrid {
    pub(crate) fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.clamp(MIN_COLS, MAX_COLS);
        let rows = rows.clamp(MIN_ROWS, MAX_ROWS);
        Self {
            cols,
            rows,
            main: ScreenBuffer::blank(rows, cols),
            alt: None,
            pending: Vec::new(),
        }
    }

    fn buf(&self) -> &ScreenBuffer {
        self.alt.as_ref().unwrap_or(&self.main)
    }

    fn buf_mut(&mut self) -> &mut ScreenBuffer {
        if self.alt.is_some() {
            self.alt.as_mut().expect("alt checked")
        } else {
            &mut self.main
        }
    }

    pub(crate) fn resize(&mut self, cols: u16, rows: u16) {
        let nc = (cols as usize).clamp(MIN_COLS, MAX_COLS);
        let nr = (rows as usize).clamp(MIN_ROWS, MAX_ROWS);
        if nc == self.cols && nr == self.rows {
            return;
        }
        let resize_buf = |b: &mut ScreenBuffer| {
            b.cells.resize_with(nr, || vec![' '; nc]);
            for row in &mut b.cells {
                row.resize(nc, ' ');
            }
            b.r = b.r.min(nr - 1);
            b.c = b.c.min(nc.saturating_sub(1));
            if let Some((sr, sc)) = b.saved {
                b.saved = Some((sr.min(nr - 1), sc.min(nc - 1)));
            }
        };
        resize_buf(&mut self.main);
        if let Some(a) = self.alt.as_mut() {
            resize_buf(a);
        }
        self.cols = nc;
        self.rows = nr;
    }

    fn linefeed(&mut self) {
        let rows = self.rows;
        let cols = self.cols;
        let b = self.buf_mut();
        if b.r + 1 >= rows {
            b.cells.remove(0);
            b.cells.push(vec![' '; cols]);
        } else {
            b.r += 1;
        }
    }

    fn reverse_index(&mut self) {
        let cols = self.cols;
        let b = self.buf_mut();
        if b.r == 0 {
            b.cells.insert(0, vec![' '; cols]);
            b.cells.pop();
        } else {
            b.r -= 1;
        }
    }

    fn clear_at_cursor_cell(&mut self, row: usize, col: usize) {
        let cols = self.cols;
        let b = self.buf_mut();
        if row >= b.cells.len() || col >= cols {
            return;
        }
        b.clear_range_in_row(row, col, col + 1, cols);
    }

    fn put_char(&mut self, ch: char) {
        if ch == '\r' {
            self.buf_mut().c = 0;
            return;
        }
        if ch == '\n' {
            self.linefeed();
            return;
        }
        if ch == '\x08' {
            let b = self.buf_mut();
            b.c = b.c.saturating_sub(1);
            return;
        }
        if ch == '\t' {
            let cols = self.cols;
            let b = self.buf_mut();
            b.c = (((b.c / 8) + 1) * 8).min(cols - 1);
            return;
        }
        if ch.is_control() || ('\u{80}'..='\u{9f}').contains(&ch) {
            return;
        }
        let w = char_cell_width(ch).max(1);
        let cols = self.cols;
        if self.buf().c >= cols || (w == 2 && self.buf().c + 1 >= cols) {
            self.buf_mut().c = 0;
            self.linefeed();
        }
        let (r, c) = {
            let b = self.buf_mut();
            (b.r, b.c)
        };
        if w == 2 {
            self.clear_at_cursor_cell(r, c);
            self.clear_at_cursor_cell(r, c + 1);
        } else {
            self.clear_at_cursor_cell(r, c);
        }
        let b = self.buf_mut();
        if r < b.cells.len() && c < cols {
            b.cells[r][c] = ch;
            if w == 2 && c + 1 < cols {
                b.cells[r][c + 1] = '\0';
            }
        }
        b.c = c + w;
    }

    fn clear_screen_all(&mut self) {
        let (rows, cols) = (self.rows, self.cols);
        let b = self.buf_mut();
        b.cells = vec![vec![' '; cols]; rows];
    }

    fn apply_csi(&mut self, raw: &str, cmd: char) {
        let private = raw.starts_with('?') || raw.starts_with('>') || raw.starts_with('<');
        let body = raw.trim_start_matches(['?', '>', '<']);
        let nums: Vec<usize> = body
            .split(';')
            .map(|part| {
                let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
                digits.parse::<usize>().unwrap_or(0)
            })
            .collect();
        let arg = |idx: usize, default: usize| -> usize {
            let v = nums.get(idx).copied().unwrap_or(0);
            if v == 0 { default } else { v }
        };
        let mode0 = nums.first().copied().unwrap_or(0);
        let rows = self.rows;
        let cols = self.cols;

        match cmd {
            'H' | 'f' => {
                let r = arg(0, 1).min(rows).max(1) - 1;
                let c = arg(1, 1).min(cols).max(1) - 1;
                let b = self.buf_mut();
                b.r = r;
                b.c = c;
            }
            'A' => {
                let b = self.buf_mut();
                b.r = b.r.saturating_sub(arg(0, 1));
            }
            'B' => {
                let b = self.buf_mut();
                b.r = (b.r + arg(0, 1)).min(rows - 1);
            }
            'C' => {
                let b = self.buf_mut();
                b.c = (b.c + arg(0, 1)).min(cols - 1);
            }
            'D' => {
                let b = self.buf_mut();
                b.c = b.c.saturating_sub(arg(0, 1));
            }
            'E' => {
                let n = arg(0, 1);
                let b = self.buf_mut();
                b.c = 0;
                b.r = (b.r + n).min(rows - 1);
            }
            'F' => {
                let n = arg(0, 1);
                let b = self.buf_mut();
                b.c = 0;
                b.r = b.r.saturating_sub(n);
            }
            'G' | '`' => {
                let b = self.buf_mut();
                b.c = arg(0, 1).min(cols).max(1) - 1;
            }
            'd' => {
                let b = self.buf_mut();
                b.r = arg(0, 1).min(rows).max(1) - 1;
            }
            'J' => match mode0 {
                0 => {
                    let (r, c) = (self.buf().r, self.buf().c);
                    let b = self.buf_mut();
                    b.clear_range_in_row(r, c, cols, cols);
                    for rr in (r + 1)..rows {
                        b.clear_row_all(rr, cols);
                    }
                }
                1 => {
                    let (r, c) = (self.buf().r, self.buf().c);
                    let b = self.buf_mut();
                    for rr in 0..r {
                        b.clear_row_all(rr, cols);
                    }
                    b.clear_range_in_row(r, 0, c + 1, cols);
                }
                _ => self.clear_screen_all(),
            },
            'K' => {
                let (r, c) = (self.buf().r, self.buf().c);
                let b = self.buf_mut();
                match mode0 {
                    0 => b.clear_range_in_row(r, c, cols, cols),
                    1 => b.clear_range_in_row(r, 0, c + 1, cols),
                    _ => b.clear_row_all(r, cols),
                }
            }
            'X' => {
                let (r, c) = (self.buf().r, self.buf().c);
                self.buf_mut().clear_range_in_row(r, c, c + arg(0, 1), cols);
            }
            'S' => {
                let n = arg(0, 1).min(rows);
                let b = self.buf_mut();
                for _ in 0..n {
                    b.cells.remove(0);
                    b.cells.push(vec![' '; cols]);
                }
            }
            'T' => {
                let n = arg(0, 1).min(rows);
                let b = self.buf_mut();
                for _ in 0..n {
                    b.cells.insert(0, vec![' '; cols]);
                    b.cells.pop();
                }
            }
            's' => {
                let (r, c) = (self.buf().r, self.buf().c);
                self.buf_mut().saved = Some((r, c));
            }
            'u' if !private => {
                if let Some((r, c)) = self.buf().saved {
                    let b = self.buf_mut();
                    b.r = r;
                    b.c = c;
                }
            }
            'h' | 'l' if private => {
                for m in &nums {
                    if matches!(*m, 47 | 1047 | 1049) {
                        if cmd == 'h' {
                            if self.alt.is_none() {
                                self.alt = Some(ScreenBuffer::blank(rows, cols));
                            }
                        } else {
                            self.alt = None;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.pending.extend_from_slice(bytes);
        if self.pending.len() > MAX_PENDING_BYTES {
            let drop_n = self.pending.len() - MAX_PENDING_BYTES / 2;
            self.pending.drain(..drop_n);
        }
        let mut i = 0usize;
        'parse: loop {
            if i >= self.pending.len() {
                break;
            }
            let b = self.pending[i];
            if b == 0x1b {
                if i + 1 >= self.pending.len() {
                    break;
                }
                let kind = self.pending[i + 1];
                match kind {
                    b'[' => {
                        let mut j = i + 2;
                        while j < self.pending.len() {
                            let c = self.pending[j];
                            if (0x40..=0x7e).contains(&c) {
                                break;
                            }
                            if !(0x20..=0x3f).contains(&c) || j - (i + 2) > 256 {
                                // 畸形 CSI：跳过 ESC 本体，把后续字节按普通字符流继续处理
                                i += 1;
                                continue 'parse;
                            }
                            j += 1;
                        }
                        if j >= self.pending.len() {
                            break;
                        }
                        let cmd = self.pending[j] as char;
                        let raw: String = String::from_utf8_lossy(&self.pending[i + 2..j]).into_owned();
                        i = j + 1;
                        self.apply_csi(&raw, cmd);
                    }
                    b']' => {
                        // OSC：BEL 或 ST(ESC \) 结束；未闭合且超长时丢弃起始符防卡死
                        let mut j = i + 2;
                        let mut end = None;
                        while j < self.pending.len() {
                            let c = self.pending[j];
                            if c == 0x07 {
                                end = Some(j + 1);
                                break;
                            }
                            if c == 0x1b {
                                if j + 1 >= self.pending.len() {
                                    break;
                                }
                                if self.pending[j + 1] == b'\\' {
                                    end = Some(j + 2);
                                    break;
                                }
                            }
                            j += 1;
                        }
                        if let Some(e) = end {
                            i = e;
                        } else if self.pending.len() - i > MAX_OSC_BYTES {
                            i += 2;
                        } else {
                            break;
                        }
                    }
                    b'(' | b')' | b'*' | b'+' => {
                        if i + 3 > self.pending.len() {
                            break;
                        }
                        i += 3;
                    }
                    _ => {
                        match kind {
                            b'7' => {
                                let (r, c) = (self.buf().r, self.buf().c);
                                self.buf_mut().saved = Some((r, c));
                            }
                            b'8' => {
                                if let Some((r, c)) = self.buf().saved {
                                    let b = self.buf_mut();
                                    b.r = r;
                                    b.c = c;
                                }
                            }
                            b'D' => self.linefeed(),
                            b'M' => self.reverse_index(),
                            b'E' => {
                                self.buf_mut().c = 0;
                                self.linefeed();
                            }
                            b'c' => {
                                let (rows, cols) = (self.rows, self.cols);
                                self.main = ScreenBuffer::blank(rows, cols);
                                self.alt = None;
                                self.pending.clear();
                                return;
                            }
                            _ => {}
                        }
                        i += 2;
                    }
                }
            } else {
                let char_len = if b < 0x80 {
                    1
                } else if (0xc2..=0xdf).contains(&b) {
                    2
                } else if (0xe0..=0xef).contains(&b) {
                    3
                } else if (0xf0..=0xf4).contains(&b) {
                    4
                } else {
                    i += 1;
                    continue;
                };
                if i + char_len > self.pending.len() {
                    // UTF-8 多字节跨 chunk 不完整：留待下一 chunk 拼接
                    break;
                }
                match std::str::from_utf8(&self.pending[i..i + char_len]) {
                    Ok(s) => {
                        if let Some(ch) = s.chars().next() {
                            self.put_char(ch);
                        }
                        i += char_len;
                    }
                    Err(_) => {
                        i += 1;
                    }
                }
            }
        }
        if i > 0 {
            self.pending.drain(..i);
        }
    }

    /// 输出当前可见屏幕文本（按视觉行顺序，去掉行尾空白与空行，宽字符半格占位不重复输出）。
    pub(crate) fn text(&self) -> String {
        let mut lines = Vec::new();
        for row in &self.buf().cells {
            let mut s = String::new();
            for &ch in row {
                if ch != '\0' {
                    s.push(ch);
                }
            }
            let trimmed = s.trim_end();
            if !trimmed.trim().is_empty() {
                lines.push(trimmed.to_string());
            }
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_cjk_occupies_two_cells_and_partial_overwrite_leaves_no_half_glyph() {
        let mut g = PtyScreenGrid::new(20, 5);
        g.feed("持仓".as_bytes()); // 占 0..4 共 4 列
        assert_eq!(g.text(), "持仓");
        // 在第 3 列（1-indexed，即“仓”的左半格）覆盖 ASCII：应连带清掉“仓”的右半格，且保留“持”
        g.feed(b"\x1b[1;3HX");
        assert_eq!(g.text(), "持X");
        // 在第一列（第 1 行第 1 列）覆盖 ASCII 清掉“持”：不应留下右侧半格
        g.feed(b"\x1b[1;1HY");
        assert_eq!(g.text(), "Y X");
    }

    #[test]
    fn split_utf8_and_csi_across_chunks_are_buffered_without_loss() {
        let mut g = PtyScreenGrid::new(40, 5);
        let s = "选项".as_bytes();
        // 第一字节 + 第二字节切开喂入
        g.feed(&s[..1]);
        assert_eq!(g.text(), "");
        g.feed(&s[1..4]);
        assert_eq!(g.text(), "选");
        g.feed(&s[4..]);
        assert_eq!(g.text(), "选项");
        // CSI 跨 chunk
        g.feed(b"\x1b[2");
        g.feed(b"J\x1b[HOK");
        assert_eq!(g.text(), "OK");
    }

    #[test]
    fn osc_and_sgr_ignored_but_screen_text_clean() {
        let mut g = PtyScreenGrid::new(60, 5);
        g.feed(b"\x1b]0;window title\x07\x1b[32mYes\x1b[0m\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\");
        assert_eq!(g.text(), "Yeslink");
    }

    #[test]
    fn alt_screen_enter_and_leave_do_not_keep_stale_menu_on_main_screen() {
        let mut g = PtyScreenGrid::new(60, 10);
        g.feed(b"main prompt\r\n");
        g.feed(b"\x1b[?1049hDo you want to proceed?\r\n1. Yes 2. No");
        assert!(g.text().contains("Do you want to proceed?"));
        g.feed(b"\x1b[?1049l");
        assert_eq!(g.text(), "main prompt");
        assert!(!g.text().contains("Do you want to proceed?"));
    }
}
