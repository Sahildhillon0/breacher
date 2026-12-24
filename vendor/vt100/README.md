# vt100, patched

`vt100` 0.15.2 from crates.io (MIT, © Jesse Luehrs, see `LICENSE`), with the changes the `ctrl+t`
terminal needs. The workspace's `[patch.crates-io]` puts it in place of the published crate.
Each change is marked `Breacher:` in the source; the rest is upstream's, unformatted and unlinted.

Fixed, each a panic that ended the whole of Breacher or lost output:

- `Row::resize` clears a wide character left in the last column without its second half.
- `Grid::set_size` keeps the saved cursor inside the grid, not only the current one.
- `Grid::set_size`, when the main screen gets shorter, moves the top rows into the scrollback
  rather than dropping the rows down to the cursor.
- `Grid::visible_rows` scrolls back further than one screen without underflowing.

Added, because the shell is told `TERM=xterm-256color`:

- the line-drawing character set (`ESC ( 0`, `ESC ) 0`, SO, SI), drawn as Unicode;
- repeating the last character (`CSI n b`);
- `Parser::take_replies`: the answers to `CSI 5 n`, `CSI 6 n` and `CSI c`, in fixed forms only.

The tests are in `harness/src/terminal.rs`.
