" Vim syntax file
" Language:     Finch
" Maintainer:   Finch Language Contributors
" Filenames:    *.finch

if exists('b:current_syntax')
  finish
endif

let s:cpo_save = &cpo
set cpo&vim

syn case match

" ---------------------------------------------------------------------------
" Keywords (exact Finch lexer keywords; excludes async/await/try/catch/throw/
" throws/defer/mutating/newtype)
" ---------------------------------------------------------------------------

" Declarations & structure
syn keyword finchKeyword
      \ import pub static init struct class enum case trait impl
      \ associatedtype typealias where let var weak
syn keyword finchKeywordFunc func nextgroup=finchFuncName skipwhite

" Contextual declarations and transfers leave actor:, move: and move(x) alone.
syn match finchKeyword /\.\@<!\<actor\ze\s\+[A-Z][A-Za-z0-9_]*/
syn match finchModifier /\.\@<!\<move\ze\s\+[A-Za-z_][A-Za-z0-9_]*\s*\%([,)]\|$\)/
syn keyword finchModifier par any

" Control flow
syn keyword finchConditional if else guard match
syn keyword finchControl return break continue

" Self, booleans, and nil
syn keyword finchSelf self
syn keyword finchSelfType Self
syn keyword finchBoolean true false
syn keyword finchNil nil

" ---------------------------------------------------------------------------
" Core types & traits (standard library)
" ---------------------------------------------------------------------------

syn keyword finchCoreType
      \ Int Int8 Int16 Int32 Int64
      \ UInt UInt8 UInt16 UInt32 UInt64
      \ Float32 Float64 Bool String Void Never
      \ Optional Result Field
      \ Array Dictionary Map Set Range ClosedRange
      \ Scope Atomic Mutex Semaphore Service Cancellation
      \ File Reader Socket Listener
      \ Hasher Ordering NormalizationForm
      \ ServiceError StartupError TimeoutError CancellationError
      \ IOError EncodeError DecodeError JsonError

syn keyword finchCoreTrait
      \ Send Drop Cursor Iterable
      \ Encode Encoder Decode Decoder RecordDecoder
      \ Debug Display Equatable Hashable Comparable Default

" Nominal UpperCamelCase types
syn match finchType /\<[A-Z][A-Za-z0-9_]*\>/

" ---------------------------------------------------------------------------
" Functions, prelude built-ins, argument labels, and leading-dot enum cases
" ---------------------------------------------------------------------------

" Function declaration name after `func`
syn match finchFuncName /\<[A-Za-z_][A-Za-z0-9_]*\>/ contained

" Ordinary lowercase function/method calls (defined before repeat/prelude/enum)
syn match finchFuncCall /\<[a-z_][A-Za-z0-9_]*\ze(/

" Repeat keywords (allow `for:` / `in:` to highlight as argument labels)
syn match finchRepeat /\<\(while\|for\|in\)\>:\@!/

" Ordered call & parameter argument labels (`ident:`, including `for:` / `in:`)
syn match finchArgLabel /\.\@<!\<[a-z][A-Za-z0-9_]*\ze:/

" Prelude built-in functions (exclude `.member` and `label:`)
syn match finchPrelude /\.\@<!\<\(print\|assert\|precondition\|scoped\|withScope\)\>:\@!/

" Leading-dot enum cases (`.ok`, `.err`, `.some`, `.none`, `.nfc`, etc.)
syn match finchEnumCase /\([A-Za-z0-9_)\]"?!.]\)\@<!\.[a-z][A-Za-z0-9_]*\>/

" ---------------------------------------------------------------------------
" Numbers (decimal, hex, binary, octal with `_` separators, and floats)
" ---------------------------------------------------------------------------

syn match finchNumber /\<0[xX]_*[0-9a-fA-F][0-9a-fA-F_]*\>/
syn match finchNumber /\<0[bB]_*[01][01_]*\>/
syn match finchNumber /\<0[oO]_*[0-7][0-7_]*\>/
syn match finchNumber /\<\d[0-9_]*\>/
syn match finchFloat  /\<\d[0-9_]*\.\d[0-9_]*\%([eE][+-]\?_*[0-9][0-9_]*\)\?\>/
syn match finchFloat  /\<\d[0-9_]*[eE][+-]\?_*[0-9][0-9_]*\>/

" ---------------------------------------------------------------------------
" Operators (multi-character longest-match before single-character)
" ---------------------------------------------------------------------------

syn match finchOperator /\.\.\.\|\.\.</
syn match finchOperator /->\|=>\|?\.\|??\|&+\|&-\|&\*/
syn match finchOperator /+=\|-=\|\*=\|\/=\|%=\|==\|!=\|<=\|>=\|&&\|||\|<<\|>>/
syn match finchOperator /[?!+\-*%<>&|^~=]/
syn match finchOperator /\/\%([/*]\)\@!/

" ---------------------------------------------------------------------------
" Compiler directives & test forms (`#if`, `#elseif`, `#else`, `#endif`,
" `@Test`, `#expect`)
" ---------------------------------------------------------------------------

syn region finchCondDirective matchgroup=finchDirective
      \ start=/^\s*#\(if\|elseif\)\>/
      \ end=/$/ keepend
      \ contains=finchCondPredicate,finchCondTarget,finchOperator,finchLineComment,finchDocComment,finchBlockComment
syn match finchDirective /^\s*#\(else\|endif\)\>/
syn keyword finchCondPredicate os arch contained
syn keyword finchCondTarget macOS Linux arm64 x86_64 contained

syn match finchAttribute /@Test\>/
syn match finchMacro /#expect\>/

" ---------------------------------------------------------------------------
" Strings, escapes, and nested interpolations
" ---------------------------------------------------------------------------

" Standard escapes (`\n`, `\r`, `\t`, `\\`, `\"`, `\'`, `\0`, `\u{HEX}`)
syn match finchEscape contained /\\["'\\nrt0]/
syn match finchEscape contained /\\u{[0-9a-fA-F]\{1,8}}/

" Raw 1-hash escapes (`\#n`, `\#u{HEX}`, etc.)
syn match finchRawEscape1 contained /\\#["'\\nrt0]/
syn match finchRawEscape1 contained /\\#u{[0-9a-fA-F]\{1,8}}/

" Raw 2-hash escapes (`\##n`, `\##u{HEX}`, etc.)
syn match finchRawEscape2 contained /\\##["'\\nrt0]/
syn match finchRawEscape2 contained /\\##u{[0-9a-fA-F]\{1,8}}/

" Nested parentheses helper inside string interpolations
syn region finchInterpolationParens start=+(+ end=+)+ transparent contained
      \ contains=TOP,finchInterpolationParens

" String interpolations (`\(...)`, `\#(...)`, `\##(...)`)
syn region finchInterpolation matchgroup=finchInterpolationDelim
      \ start=+\\(+ end=+)+ contained
      \ contains=TOP,finchInterpolationParens
syn region finchRawInterpolation1 matchgroup=finchInterpolationDelim
      \ start=+\\#(+ end=+)+ contained
      \ contains=TOP,finchInterpolationParens
syn region finchRawInterpolation2 matchgroup=finchInterpolationDelim
      \ start=+\\##(+ end=+)+ contained
      \ contains=TOP,finchInterpolationParens

" Standard single-line & multiline strings (multiline defined AFTER single-line)
syn region finchString start=+"+ end=+"+ oneline
      \ contains=finchEscape,finchInterpolation,@Spell
syn region finchMultilineString start=+"""+ end=+"""+
      \ contains=finchEscape,finchInterpolation,@Spell fold

" Formatted strings nest ordinary Finch expressions and dynamic dimensions.
syn region finchFormatField matchgroup=finchInterpolationDelim
      \ start=+{+ end=+}+ contained
      \ contains=TOP,finchFormatField,finchInterpolationParens
syn match finchFormatEscape contained /{{\|}}/
syn region finchFormatString start=+\<f"+ end=+"+ oneline
      \ contains=finchEscape,finchFormatField,finchFormatEscape,@Spell
syn region finchFormatMultilineString start=+\<f"""+ end=+"""+
      \ contains=finchEscape,finchFormatField,finchFormatEscape,@Spell fold

" Raw 1-hash single-line & multiline strings (`#"..."#`, `#"""..."""#`)
syn region finchRawString1 start=+#"+ end=+"#+ oneline
      \ contains=finchRawEscape1,finchRawInterpolation1,@Spell
syn region finchRawMultilineString1 start=+#"""+ end=+"""#+
      \ contains=finchRawEscape1,finchRawInterpolation1,@Spell fold

" Raw 2-hash single-line & multiline strings (`##"..."##`, `##"""..."""##`)
syn region finchRawString2 start=+##"+ end=+"##+ oneline
      \ contains=finchRawEscape2,finchRawInterpolation2,@Spell
syn region finchRawMultilineString2 start=+##"""+ end=+"""##+
      \ contains=finchRawEscape2,finchRawInterpolation2,@Spell fold

" ---------------------------------------------------------------------------
" Comments (`//`, `///` doc comments, and nestable `/* ... */`)
" ---------------------------------------------------------------------------

syn keyword finchTodo contained TODO FIXME NOTE XXX

syn match finchLineComment +//.*$+ contains=finchTodo,@Spell
syn match finchDocComment +///\%(/\@!.*\)$+ contains=finchTodo,@Spell
syn region finchBlockComment start=+/\*+ end=+\*/+
      \ contains=finchBlockComment,finchTodo,@Spell fold

" ---------------------------------------------------------------------------
" Synchronization
" ---------------------------------------------------------------------------

syn sync minlines=200

" ---------------------------------------------------------------------------
" Default highlight links
" ---------------------------------------------------------------------------

hi def link finchKeyword            Keyword
hi def link finchKeywordFunc        Keyword
hi def link finchModifier           Keyword
hi def link finchControl            Keyword
hi def link finchSelf               Keyword
hi def link finchConditional        Conditional
hi def link finchRepeat             Repeat

hi def link finchFuncName           Function
hi def link finchFuncCall           Function
hi def link finchPrelude            Function

hi def link finchSelfType           Type
hi def link finchCoreType           Type
hi def link finchCoreTrait          Type
hi def link finchType               Type

hi def link finchBoolean            Boolean
hi def link finchNil                Constant
hi def link finchEnumCase           Constant
hi def link finchCondTarget         Constant

hi def link finchNumber             Number
hi def link finchFloat              Float

hi def link finchString             String
hi def link finchFormatString       String
hi def link finchFormatMultilineString String
hi def link finchFormatEscape       SpecialChar
hi def link finchMultilineString    String
hi def link finchRawString1         String
hi def link finchRawMultilineString1 String
hi def link finchRawString2         String
hi def link finchRawMultilineString2 String

hi def link finchEscape             SpecialChar
hi def link finchRawEscape1         SpecialChar
hi def link finchRawEscape2         SpecialChar
hi def link finchInterpolationDelim Special

hi def link finchDirective          PreProc
hi def link finchCondPredicate      PreProc
hi def link finchAttribute          PreProc
hi def link finchMacro              PreProc

hi def link finchLineComment        Comment
hi def link finchBlockComment       Comment
hi def link finchDocComment         SpecialComment
hi def link finchTodo               Todo

hi def link finchOperator           Operator
hi def link finchArgLabel           Label

let b:current_syntax = 'finch'

let &cpo = s:cpo_save
unlet s:cpo_save
