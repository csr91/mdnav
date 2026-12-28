//! The result table of the `:@sql` studio: which cell the cursor is on, what
//! is selected and what copying it gives. Copies always carry the whole
//! values, even the ones drawn cut.

use std::{cell::Cell, ops::RangeInclusive};

use crate::sql::QueryResult;

/// Widest a column is drawn. The full value is one `y` away.
const MAX_COLUMN: usize = 40;

#[derive(Default)]
pub struct ResultGrid {
    pub row: usize,
    pub col: usize,
    /// The other corner of the selection.
    anchor: Option<(usize, usize)>,
    whole_rows: bool,
    /// First row and column drawn: they follow the cursor.
    top: Cell<usize>,
    left: Cell<usize>,
}

impl ResultGrid {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn move_by(&mut self, result: &QueryResult, rows: isize, cols: isize) {
        let last_row = result.rows.len().saturating_sub(1);
        let last_col = result.columns.len().saturating_sub(1);
        self.row = self.row.saturating_add_signed(rows).min(last_row);
        self.col = self.col.saturating_add_signed(cols).min(last_col);
    }

    pub fn is_selecting(&self) -> bool {
        self.anchor.is_some()
    }

    /// Starts a selection at the cursor unless there is one already.
    pub fn start_selection(&mut self) {
        self.anchor.get_or_insert((self.row, self.col));
    }

    pub fn clear_selection(&mut self) {
        self.anchor = None;
        self.whole_rows = false;
    }

    /// `v` and `V`: start, switch between cells and whole rows, or stop.
    pub fn toggle_selection(&mut self, whole_rows: bool) {
        if self.is_selecting() && self.whole_rows == whole_rows {
            self.clear_selection();
        } else {
            self.start_selection();
            self.whole_rows = whole_rows;
        }
    }

    pub fn select_all(&mut self, result: &QueryResult) {
        self.clear_selection();
        self.anchor = Some((0, 0));
        self.move_by(result, isize::MAX, isize::MAX);
    }

    /// The selected rows and columns: just the cursor's cell when nothing
    /// else is selected.
    pub fn range(&self, result: &QueryResult) -> (RangeInclusive<usize>, RangeInclusive<usize>) {
        let (row, col) = self.anchor.unwrap_or((self.row, self.col));
        let rows = self.row.min(row)..=self.row.max(row);
        let cols = if self.whole_rows {
            0..=result.columns.len().saturating_sub(1)
        } else {
            self.col.min(col)..=self.col.max(col)
        };
        (rows, cols)
    }

    /// What copying gives, plus how to tell the user. One cell is copied as
    /// it is; more go tab separated, which spreadsheets split into cells.
    pub fn copy(&self, result: &QueryResult, headers: bool) -> Option<(String, String)> {
        let (rows, cols) = self.range(result);
        let selected = result.rows.get(rows.clone())?;
        let count = selected.len() * cols.clone().count();
        if count == 1 && !headers {
            let value = selected[0].get(self.col)?.clone();
            return Some((value, String::from("Celda copiada")));
        }
        let join = |values: &[String]| {
            values
                .iter()
                .map(|value| tsv_field(value))
                .collect::<Vec<_>>()
                .join("\t")
        };
        let mut lines = Vec::new();
        if headers {
            lines.push(join(result.columns.get(cols.clone())?));
        }
        for row in selected {
            lines.push(join(row.get(cols.clone())?));
        }
        let with = if headers { " con encabezados" } else { "" };
        let what = format!(
            "Copiado: {} fila(s) x {} columna(s){with}",
            selected.len(),
            cols.count()
        );
        Some((lines.join("\n"), what))
    }

    /// Width of each column: enough for its widest value, up to a limit.
    pub fn widths(result: &QueryResult) -> Vec<usize> {
        let width = |index: usize, name: &String| {
            result
                .rows
                .iter()
                .filter_map(|row| row.get(index))
                .chain([name])
                .map(|value| value.chars().take(MAX_COLUMN).count())
                .max()
                .unwrap_or(0)
        };
        let columns = result.columns.iter().enumerate();
        columns.map(|(index, name)| width(index, name)).collect()
    }

    /// First row and column to draw in `height` rows and `width` columns so
    /// the cursor is in view. `gap` separates the columns.
    pub fn scroll_to(
        &self,
        widths: &[usize],
        gap: usize,
        height: usize,
        width: usize,
    ) -> (usize, usize) {
        let lowest = (self.row + 1).saturating_sub(height);
        self.top.set(self.top.get().clamp(lowest, self.row));

        let mut left = self.left.get().min(self.col);
        while left < self.col {
            let used: usize = widths[left..=self.col].iter().map(|w| w + gap).sum();
            if used <= width + gap {
                break;
            }
            left += 1;
        }
        self.left.set(left);
        (self.top.get(), left)
    }
}

/// Quoted the way spreadsheets expect when it holds a separator.
fn tsv_field(value: &str) -> String {
    if value.contains(['\t', '\n', '\r', '"']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result() -> QueryResult {
        let row = |values: [&str; 3]| values.map(String::from).to_vec();
        QueryResult {
            columns: row(["id", "nombre", "nota"]),
            rows: vec![
                row(["1", "ana", "a\tb"]),
                row(["2", "beto", "x"]),
                row(["3", "caro", &"z".repeat(90)]),
            ],
            rows_affected: None,
            offset: 0,
            has_more: false,
            elapsed: std::time::Duration::ZERO,
            error: None,
        }
    }

    fn copied(grid: &ResultGrid, headers: bool) -> String {
        grid.copy(&result(), headers).unwrap().0
    }

    #[test]
    fn copies_the_cell_the_block_the_rows_or_everything() {
        let result = result();
        let mut grid = ResultGrid::default();
        grid.move_by(&result, 0, 2);
        assert_eq!(copied(&grid, false), "a\tb");
        assert_eq!(copied(&grid, true), "nota\n\"a\tb\"");

        grid.move_by(&result, 1, -1);
        grid.toggle_selection(false);
        grid.move_by(&result, -1, -9);
        assert_eq!(copied(&grid, false), "1\tana\n2\tbeto");

        grid.toggle_selection(true);
        assert_eq!(copied(&grid, false), "1\tana\t\"a\tb\"\n2\tbeto\tx");
        grid.toggle_selection(true);
        assert!(!grid.is_selecting());

        grid.select_all(&result);
        assert!(copied(&grid, true).starts_with("id\tnombre\tnota\n1\t"));
        assert!(copied(&grid, false).ends_with(&"z".repeat(90)));
    }

    #[test]
    fn copying_an_empty_result_gives_nothing() {
        let mut empty = result();
        empty.rows.clear();
        assert!(ResultGrid::default().copy(&empty, true).is_none());
    }

    #[test]
    fn the_view_follows_the_cursor() {
        let result = result();
        let widths = ResultGrid::widths(&result);
        assert_eq!(widths, [2, 6, 40]);
        let mut grid = ResultGrid::default();
        assert_eq!(grid.scroll_to(&widths, 2, 2, 20), (0, 0));
        grid.move_by(&result, 2, 1);
        assert_eq!(grid.scroll_to(&widths, 2, 2, 20), (1, 0));
        grid.move_by(&result, 0, 1);
        assert_eq!(grid.scroll_to(&widths, 2, 2, 20), (1, 2));
        grid.move_by(&result, -9, -9);
        assert_eq!(grid.scroll_to(&widths, 2, 2, 20), (0, 0));
    }
}
