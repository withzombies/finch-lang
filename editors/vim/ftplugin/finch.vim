" Vim filetype plugin for Finch
" Language:     Finch
" Maintainer:   Finch Language Contributors

if exists('b:did_ftplugin')
  finish
endif
let b:did_ftplugin = 1

let s:cpo_save = &cpo
set cpo&vim

setlocal commentstring=//\ %s
setlocal comments=sO:*\ -,mO:*\ \ ,exO:*/,s1:/*,mb:*,ex:*/,:///,://
setlocal suffixesadd=.finch
setlocal formatoptions-=t formatoptions+=croql

let b:undo_ftplugin = 'setlocal commentstring< comments< suffixesadd< formatoptions<'

let &cpo = s:cpo_save
unlet s:cpo_save
