//! Files that a program carries with it, as one read-only table.
//!
//! All numbers are little-endian `u64` and count from the start of the table:
//!
//! ```text
//! magic | length of the table | number of files | entries | names | contents
//! entry: where the name starts, its length, where the content starts, its length
//! ```
//!
//! The entries are sorted by the bytes of their names, for a binary search. There are
//! no addresses inside, so nothing has to be changed when the program is loaded.
//!
//! The program has one list with the address of each table that it uses. `main` hands
//! it to the runtime. Finch only has an index into it, which the runtime checks.

/// The first eight bytes, so a reader never takes something else for a table.
pub const MAGIC: [u8; 8] = *b"finchpk1";
pub const WORD: usize = 8;
/// The magic, the length and the number of files.
pub const HEAD: usize = 3 * WORD;
pub const ENTRY: usize = 4 * WORD;

/// The linker's name for the files that `package` packs as `name`. The lengths keep
/// `a_b` with `c` apart from `a` with `b_c`.
pub fn symbol(package: &str, name: &str) -> String {
    format!("{SYMBOL_PREFIX}{}_{package}_{name}", package.len())
}

/// How every such name begins.
pub const SYMBOL_PREFIX: &str = "finch_files_";
