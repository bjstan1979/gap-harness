//! The terminal backend, corrected for emoji of disputed width.
//!
//! Characters like `⚠️` and `❤️` end in U+FE0F. Ratatui counts them as two
//! columns, but some terminals (tmux 3.4 among them) advance by one. Ratatui
//! 0.30 writes the second column right behind the emoji without moving the
//! cursor, which shifts the rest of the line wherever a terminal advances by
//! two; leaving that column alone keeps stale characters where it advances by
//! one. Clearing it first and then placing the cursor is right on both.
use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::{Cell, CellWidth as _};
use ratatui::layout::{Position, Size};
use std::io;

pub(super) struct EmojiSafe<W: io::Write>(CrosstermBackend<W>);

impl<W: io::Write> EmojiSafe<W> {
    pub(super) fn new(writer: W) -> Self {
        Self(CrosstermBackend::new(writer))
    }
}

impl<W: io::Write> io::Write for EmojiSafe<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        io::Write::write(&mut self.0, data)
    }

    fn flush(&mut self) -> io::Result<()> {
        io::Write::flush(&mut self.0)
    }
}

impl<W: io::Write> Backend for EmojiSafe<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut run: Vec<(u16, u16, &Cell)> = Vec::new();
        let mut covered = None;
        for (x, y, cell) in content {
            if covered == Some((x, y)) {
                continue;
            }
            if cell.cell_width() < 2 || !cell.symbol().contains('\u{fe0f}') {
                run.push((x, y, cell));
                continue;
            }
            let mut blank = cell.clone();
            blank.set_symbol(" ");
            // Every call places the cursor before its first cell.
            self.0.draw(run.drain(..))?;
            self.0.draw(std::iter::once((x + 1, y, &blank)))?;
            self.0.draw(std::iter::once((x, y, cell)))?;
            covered = Some((x + 1, y));
        }
        if run.is_empty() {
            return Ok(());
        }
        self.0.draw(run.into_iter())
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.0.append_lines(n)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.0.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.0.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.0.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.0.set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.0.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.0.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        self.0.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.0.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    #[derive(Clone, Default)]
    struct Sink(Rc<RefCell<Vec<u8>>>);
    impl io::Write for Sink {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn emoji_is_drawn_over_a_cleared_column_and_the_cursor_placed_after_it() {
        let cell = |symbol: &str| {
            let mut cell = Cell::default();
            cell.set_symbol(symbol);
            cell
        };
        let (a, emoji, hidden, b, wide, c) = (
            cell("a"),
            cell("⚠️"),
            cell("X"),
            cell("b"),
            cell("中"),
            cell("c"),
        );
        let sink = Sink::default();
        let mut backend = EmojiSafe::new(sink.clone());
        let cells = [
            (0, 0, &a),
            (1, 0, &emoji),
            (2, 0, &hidden),
            (3, 0, &b),
            (4, 0, &wide),
            (6, 0, &c),
        ];
        backend.draw(cells.into_iter()).unwrap();
        let text = String::from_utf8(sink.0.take()).unwrap();
        // Keep cursor moves (CSI row;col H) and text, drop colors.
        let plain = regex::Regex::new("\x1b\\[[0-9;]*m")
            .unwrap()
            .replace_all(&text, "")
            .replace("\x1b[1;", "<")
            .replace('H', ">");
        assert_eq!(plain, "<1>a<3> <2>⚠️<4>b中<7>c");
    }
}
