# Finch for Vim and Neovim

Syntax highlighting, filetype detection, filetype plugin settings, and indentation for [Finch](../../README.md) (`.finch`) source files.

## Files

- `ftdetect/finch.vim` — associates `*.finch` with filetype `finch`
- `syntax/finch.vim` — Finch keywords, contextual actor declarations and `move` arguments, prelude built-ins, core types and traits, `#if` directives, `@Test` / `#expect` / `#require`, single/multiline/raw strings with escapes and nested f-string fields, `///` doc comments, nestable `/* ... */` block comments, numbers, operators, argument labels, and leading-dot enum cases
- `ftplugin/finch.vim` — `commentstring`, `comments`, `suffixesadd`, and `b:undo_ftplugin`
- `indent/finch.vim` — brace, parenthesis, bracket, and `match` arm indentation with `b:undo_indent`

## Installation

### Manual copy (Vim)

```sh
mkdir -p ~/.vim/{ftdetect,syntax,ftplugin,indent}
cp editors/vim/ftdetect/finch.vim ~/.vim/ftdetect/
cp editors/vim/syntax/finch.vim   ~/.vim/syntax/
cp editors/vim/ftplugin/finch.vim ~/.vim/ftplugin/
cp editors/vim/indent/finch.vim   ~/.vim/indent/
```

### Manual copy (Neovim)

```sh
mkdir -p ~/.config/nvim/{ftdetect,syntax,ftplugin,indent}
cp editors/vim/ftdetect/finch.vim ~/.config/nvim/ftdetect/
cp editors/vim/syntax/finch.vim   ~/.config/nvim/syntax/
cp editors/vim/ftplugin/finch.vim ~/.config/nvim/ftplugin/
cp editors/vim/indent/finch.vim   ~/.config/nvim/indent/
```

### Vim 8+ / Neovim native packages

```sh
mkdir -p ~/.vim/pack/finch/start
ln -s /path/to/finch-lang/editors/vim ~/.vim/pack/finch/start/finch
```

### Plugin managers

With `vim-plug`:

```vim
Plug '/path/to/finch-lang', { 'rtp': 'editors/vim' }
```

With `lazy.nvim`:

```lua
{ dir = "/path/to/finch-lang/editors/vim" }
```

## Verification

Open any `.finch` file with syntax and filetype plugins enabled (`syntax enable` and `filetype plugin indent on` in `~/.vimrc`), then run:

```vim
:set filetype?
:echo b:current_syntax
```

Both should report `finch`.
