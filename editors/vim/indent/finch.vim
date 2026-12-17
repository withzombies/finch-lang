" Vim indent file for Finch
" Language:     Finch
" Maintainer:   Finch Language Contributors

if exists('b:did_indent')
  finish
endif
let b:did_indent = 1

let s:cpo_save = &cpo
set cpo&vim

setlocal indentexpr=GetFinchIndent(v:lnum)
setlocal indentkeys=0{,0},0),0],!^F,o,O,e,=case\ ,=else

let b:undo_indent = 'setlocal indentexpr< indentkeys<'

if exists('*GetFinchIndent')
  let &cpo = s:cpo_save
  unlet s:cpo_save
  finish
endif

function! s:StripLineComment(line) abort
  " Remove trailing // comments outside of double-quoted strings.
  let l:in_str = 0
  let l:escaped = 0
  let l:len = strlen(a:line)
  let l:i = 0
  while l:i < l:len
    let l:ch = a:line[l:i]
    if l:in_str
      if l:escaped
        let l:escaped = 0
      elseif l:ch ==# '\'
        let l:escaped = 1
      elseif l:ch ==# '"'
        let l:in_str = 0
      endif
    else
      if l:ch ==# '"'
        let l:in_str = 1
      elseif l:ch ==# '/' && l:i + 1 < l:len && a:line[l:i + 1] ==# '/'
        return substitute(strpart(a:line, 0, l:i), '\s\+$', '', '')
      endif
    endif
    let l:i += 1
  endwhile
  return substitute(a:line, '\s\+$', '', '')
endfunction

function! GetFinchIndent(lnum) abort
  let l:prev_lnum = prevnonblank(a:lnum - 1)
  if l:prev_lnum == 0
    return 0
  endif

  let l:curr = getline(a:lnum)
  let l:curr_trim = substitute(l:curr, '^\s\+', '', '')
  let l:prev_raw = getline(l:prev_lnum)
  let l:prev = s:StripLineComment(l:prev_raw)
  let l:prev_trim = substitute(l:prev, '^\s\+', '', '')

  " Align block comment continuation lines (`/*` -> ` *`).
  if l:curr_trim =~# '^\*'
    if l:prev_raw =~# '^\s*/\*'
      return indent(l:prev_lnum) + 1
    endif
    if l:prev_raw =~# '^\s*\*'
      return indent(l:prev_lnum)
    endif
  endif
  if l:prev_raw =~# '^\s*\*.*\*/\s*$'
    return max([indent(l:prev_lnum) - 1, 0])
  endif

  " Align closing brace/paren/bracket directly with its opening line.
  if l:curr_trim =~# '^[}\])]'
    let l:close_ch = l:curr_trim[0]
    let l:open_ch = l:close_ch ==# '}' ? '{' : (l:close_ch ==# ')' ? '(' : '[')
    let l:save_pos = getpos('.')
    call cursor(a:lnum, match(l:curr, '^[ \t]*') + 1)
    let l:skip = 'synIDattr(synID(line("."), col("."), 1), "name") =~# "Comment\\|String"'
    let l:match_lnum = searchpair(escape(l:open_ch, '['), '', escape(l:close_ch, ']'), 'bW', l:skip)
    call setpos('.', l:save_pos)
    if l:match_lnum > 0
      return indent(l:match_lnum)
    endif
    return max([indent(l:prev_lnum) - shiftwidth(), 0])
  endif

  let l:ind = indent(l:prev_lnum)

  " Indent after opening `{`, `(`, `[` or a multi-line `case ... =>` arm.
  if l:prev =~# '[{(\[]\s*$' || l:prev =~# '=>\s*$'
    let l:ind += shiftwidth()
  endif

  " Dedent a `case` arm if the previous line was a single-statement body
  " under a multi-line `case ... =>` arm.
  if l:curr_trim =~# '^case\>' && l:prev_trim !~# '^case\>' && l:prev !~# '{\s*$'
    let l:ind = max([l:ind - shiftwidth(), 0])
  endif

  " Handle multi-line return type continuation (`-> ... {`) returning body indent.
  if l:curr_trim =~# '^->' && l:prev !~# '[{(\[]\s*$'
    let l:ind += shiftwidth()
  endif

  return l:ind
endfunction

let &cpo = s:cpo_save
unlet s:cpo_save
