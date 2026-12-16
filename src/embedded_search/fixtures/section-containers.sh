# Check for rg availability
if ! 'hash' rg 2>/dev/null && ! 'typeset' -f rg >/dev/null 2>&1; then
  function rg {
  if [[ -x /x/claude ]]; then
    local _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare || return 2
    \builtin unset _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare || return 2
    local +i _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare
    _cc_named= _cc_tell= _cc_root= _cc_here= _cc_bare=
    for _cc_word in ${1+"$@"}; do case "$_cc_word" in *Containers*|*containers*) _cc_named=1 ;; /Users/me/Library|/Users/me/Library/|/Users/me|/Users/me/|/Users|/Users/|/private/var/me/Library|/private/var/me/Library/|/private/var/me|/private/var/me/|/private/var|/private/var/|/private|/private/|/) _cc_root=1 ;; .|./) _cc_here=1 ;; --files) _cc_bare=x ;; -*) ;; *) _cc_bare=x${_cc_bare:+x} ;; esac; done
    _cc_word=
    if [[ -n $_cc_root && ( -n $_cc_here || -z $_cc_bare ) ]]; then _cc_named=1; fi
    _cc_tell=1; if [[ $_cc_bare == x && -c /dev/fd/0 ]]; then _cc_here=1; fi
    if [[ -z $_cc_named ]]; then
      if [[ . -ef /Users/me/Library ]]; then set -- '--glob=!/Containers' '--glob=!/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /Users/me ]]; then set -- '--glob=!/Library/Containers' '--glob=!/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /Users ]]; then set -- '--glob=!/me/Library/Containers' '--glob=!/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private/var/me/Library ]]; then set -- '--glob=!/Containers' '--glob=!/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private/var/me ]]; then set -- '--glob=!/Library/Containers' '--glob=!/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private/var ]]; then set -- '--glob=!/me/Library/Containers' '--glob=!/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private ]]; then set -- '--glob=!/var/me/Library/Containers' '--glob=!/var/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ -n $_cc_root || . -ef / ]]; then set -- '--glob=!/Users/me/Library/Containers' '--glob=!//Users/me/Library/Containers' '--glob=!/Users/me/Library/Group Containers' '--glob=!//Users/me/Library/Group Containers' '--glob=!/private/var/me/Library/Containers' '--glob=!//private/var/me/Library/Containers' '--glob=!/private/var/me/Library/Group Containers' '--glob=!//private/var/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ -n $_cc_tell && ( -n $_cc_root || ( -n $_cc_here && ( . -ef /Users/me/Library || . -ef /Users/me || . -ef /Users || . -ef /private/var/me/Library || . -ef /private/var/me || . -ef /private/var || . -ef /private || . -ef / ) ) ) ]]; then _cc_word=$(printf '%s\n' 'rg: skips ~/Library/Containers and ~/Library/Group Containers (data from other apps). To search one, give its path.' >&2) || true; fi
    fi
  if [[ -n ${ZSH_VERSION:-} || -n ${ZSH_EVAL_CONTEXT:-} ]]; then
    ( ! \builtin jobs -Z \_ 2>/dev/null; ARGV0=rg /x/claude ${1+"$@"} || \builtin return "$(( $? > 127 ? 2 : $? ))" )
  elif [[ "$OSTYPE" == "msys" ]] || [[ "$OSTYPE" == "cygwin" ]] || [[ "$OSTYPE" == "win32" ]]; then
    ARGV0=rg /x/claude ${1+"$@"}
  else
    (exec -a rg /x/claude ${1+"$@"})
  fi
  elif [[ -x /Users/me/.local/bin/claude ]]; then
    local _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare || return 2
    \builtin unset _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare || return 2
    local +i _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare
    _cc_named= _cc_tell= _cc_root= _cc_here= _cc_bare=
    for _cc_word in ${1+"$@"}; do case "$_cc_word" in *Containers*|*containers*) _cc_named=1 ;; /Users/me/Library|/Users/me/Library/|/Users/me|/Users/me/|/Users|/Users/|/private/var/me/Library|/private/var/me/Library/|/private/var/me|/private/var/me/|/private/var|/private/var/|/private|/private/|/) _cc_root=1 ;; .|./) _cc_here=1 ;; --files) _cc_bare=x ;; -*) ;; *) _cc_bare=x${_cc_bare:+x} ;; esac; done
    _cc_word=
    if [[ -n $_cc_root && ( -n $_cc_here || -z $_cc_bare ) ]]; then _cc_named=1; fi
    _cc_tell=1; if [[ $_cc_bare == x && -c /dev/fd/0 ]]; then _cc_here=1; fi
    if [[ -z $_cc_named ]]; then
      if [[ . -ef /Users/me/Library ]]; then set -- '--glob=!/Containers' '--glob=!/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /Users/me ]]; then set -- '--glob=!/Library/Containers' '--glob=!/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /Users ]]; then set -- '--glob=!/me/Library/Containers' '--glob=!/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private/var/me/Library ]]; then set -- '--glob=!/Containers' '--glob=!/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private/var/me ]]; then set -- '--glob=!/Library/Containers' '--glob=!/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private/var ]]; then set -- '--glob=!/me/Library/Containers' '--glob=!/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private ]]; then set -- '--glob=!/var/me/Library/Containers' '--glob=!/var/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ -n $_cc_root || . -ef / ]]; then set -- '--glob=!/Users/me/Library/Containers' '--glob=!//Users/me/Library/Containers' '--glob=!/Users/me/Library/Group Containers' '--glob=!//Users/me/Library/Group Containers' '--glob=!/private/var/me/Library/Containers' '--glob=!//private/var/me/Library/Containers' '--glob=!/private/var/me/Library/Group Containers' '--glob=!//private/var/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ -n $_cc_tell && ( -n $_cc_root || ( -n $_cc_here && ( . -ef /Users/me/Library || . -ef /Users/me || . -ef /Users || . -ef /private/var/me/Library || . -ef /private/var/me || . -ef /private/var || . -ef /private || . -ef / ) ) ) ]]; then _cc_word=$(printf '%s\n' 'rg: skips ~/Library/Containers and ~/Library/Group Containers (data from other apps). To search one, give its path.' >&2) || true; fi
    fi
  if [[ -n ${ZSH_VERSION:-} || -n ${ZSH_EVAL_CONTEXT:-} ]]; then
    ( ! \builtin jobs -Z \_ 2>/dev/null; ARGV0=rg /Users/me/.local/bin/claude ${1+"$@"} || \builtin return "$(( $? > 127 ? 2 : $? ))" )
  elif [[ "$OSTYPE" == "msys" ]] || [[ "$OSTYPE" == "cygwin" ]] || [[ "$OSTYPE" == "win32" ]]; then
    ARGV0=rg /Users/me/.local/bin/claude ${1+"$@"}
  else
    (exec -a rg /Users/me/.local/bin/claude ${1+"$@"})
  fi
  else if [[ -n ${ZSH_VERSION:-} || -n ${ZSH_EVAL_CONTEXT:-} ]]; then ( ! \builtin jobs -Z \_ 2>/dev/null; command rg ${1+"$@"} || \builtin return "$(( $? > 127 ? 2 : $? ))" ); else command rg ${1+"$@"}; fi; fi
}
fi
# Shadow find/grep with embedded bfs/ugrep
unalias find 2>/dev/null || true
unalias grep 2>/dev/null || true
function find {
  if [[ -x /x/claude ]]; then
    local _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare || return 2
    \builtin unset _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare || return 2
    local +i _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare
    _cc_named= _cc_tell= _cc_root= _cc_here= _cc_bare=
    for _cc_word in ${1+"$@"}; do case "$_cc_word" in *Containers*|*containers*|-exec|-execdir|-ok|-okdir|-delete|-rm|-fprint|-fprint0|-fprintf|-fls|-print0) _cc_named=1 ;; /Users/me/Library|/Users/me/Library/|/Users/me|/Users/me/|/Users|/Users/|/private/var/me/Library|/private/var/me/Library/|/private/var/me|/private/var/me/|/private/var|/private/var/|/private|/private/|/) _cc_root=1 ;; .|./) _cc_here=1 ;; esac; done
    _cc_word=
    case "${1--print}" in -[a-z][a-z]*|'('|'!') _cc_here=1 ;; esac
    if [[ -z $_cc_named ]]; then
      if [[ -e /Users/me/Library/Containers ]]; then _cc_tell=1; set -- -exclude '(' -type d -name Containers -iname Containers -samefile /Users/me/Library/Containers ')' ${1+"$@"}; fi
      if [[ -e '/Users/me/Library/Group Containers' ]]; then _cc_tell=1; set -- -exclude '(' -type d -name 'Group Containers' -iname 'Group Containers' -samefile '/Users/me/Library/Group Containers' ')' ${1+"$@"}; fi
      if [[ -n $_cc_tell && ( -n $_cc_root || ( -n $_cc_here && ( . -ef /Users/me/Library || . -ef /Users/me || . -ef /Users || . -ef /private/var/me/Library || . -ef /private/var/me || . -ef /private/var || . -ef /private || . -ef / ) ) ) ]]; then _cc_word=$(printf '%s\n' 'find: skips ~/Library/Containers and ~/Library/Group Containers (data from other apps). To search one, give its path.' >&2) || true; fi
    fi
  if [[ -n ${ZSH_VERSION:-} || -n ${ZSH_EVAL_CONTEXT:-} ]]; then
    ( ! \builtin jobs -Z \_ 2>/dev/null; ARGV0=bfs /x/claude -S dfs -regextype findutils-default ${1+"$@"} || \builtin return "$(( $? > 127 ? 2 : $? ))" )
  elif [[ "$OSTYPE" == "msys" ]] || [[ "$OSTYPE" == "cygwin" ]] || [[ "$OSTYPE" == "win32" ]]; then
    ARGV0=bfs /x/claude -S dfs -regextype findutils-default ${1+"$@"}
  else
    (exec -a bfs /x/claude -S dfs -regextype findutils-default ${1+"$@"})
  fi
  elif [[ -x /Users/me/.local/bin/claude ]]; then
    local _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare || return 2
    \builtin unset _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare || return 2
    local +i _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare
    _cc_named= _cc_tell= _cc_root= _cc_here= _cc_bare=
    for _cc_word in ${1+"$@"}; do case "$_cc_word" in *Containers*|*containers*|-exec|-execdir|-ok|-okdir|-delete|-rm|-fprint|-fprint0|-fprintf|-fls|-print0) _cc_named=1 ;; /Users/me/Library|/Users/me/Library/|/Users/me|/Users/me/|/Users|/Users/|/private/var/me/Library|/private/var/me/Library/|/private/var/me|/private/var/me/|/private/var|/private/var/|/private|/private/|/) _cc_root=1 ;; .|./) _cc_here=1 ;; esac; done
    _cc_word=
    case "${1--print}" in -[a-z][a-z]*|'('|'!') _cc_here=1 ;; esac
    if [[ -z $_cc_named ]]; then
      if [[ -e /Users/me/Library/Containers ]]; then _cc_tell=1; set -- -exclude '(' -type d -name Containers -iname Containers -samefile /Users/me/Library/Containers ')' ${1+"$@"}; fi
      if [[ -e '/Users/me/Library/Group Containers' ]]; then _cc_tell=1; set -- -exclude '(' -type d -name 'Group Containers' -iname 'Group Containers' -samefile '/Users/me/Library/Group Containers' ')' ${1+"$@"}; fi
      if [[ -n $_cc_tell && ( -n $_cc_root || ( -n $_cc_here && ( . -ef /Users/me/Library || . -ef /Users/me || . -ef /Users || . -ef /private/var/me/Library || . -ef /private/var/me || . -ef /private/var || . -ef /private || . -ef / ) ) ) ]]; then _cc_word=$(printf '%s\n' 'find: skips ~/Library/Containers and ~/Library/Group Containers (data from other apps). To search one, give its path.' >&2) || true; fi
    fi
  if [[ -n ${ZSH_VERSION:-} || -n ${ZSH_EVAL_CONTEXT:-} ]]; then
    ( ! \builtin jobs -Z \_ 2>/dev/null; ARGV0=bfs /Users/me/.local/bin/claude -S dfs -regextype findutils-default ${1+"$@"} || \builtin return "$(( $? > 127 ? 2 : $? ))" )
  elif [[ "$OSTYPE" == "msys" ]] || [[ "$OSTYPE" == "cygwin" ]] || [[ "$OSTYPE" == "win32" ]]; then
    ARGV0=bfs /Users/me/.local/bin/claude -S dfs -regextype findutils-default ${1+"$@"}
  else
    (exec -a bfs /Users/me/.local/bin/claude -S dfs -regextype findutils-default ${1+"$@"})
  fi
  else if [[ -n ${ZSH_VERSION:-} || -n ${ZSH_EVAL_CONTEXT:-} ]]; then ( ! \builtin jobs -Z \_ 2>/dev/null; command find ${1+"$@"} || \builtin return "$(( $? > 127 ? 2 : $? ))" ); else command find ${1+"$@"}; fi; fi
}
function grep {
  local _cc_a
  for _cc_a in ${1+"$@"}; do
    case "$_cc_a" in -*-filter*|-*-pager*|-*-view*|-*-format-open*|-*-config*|---*|-@*|-*-save-config*|-[Zz]*|-[!-]*[Zz]*|--null|--null-data) if [[ -n ${ZSH_VERSION:-} || -n ${ZSH_EVAL_CONTEXT:-} ]]; then ( ! \builtin jobs -Z \_ 2>/dev/null; command grep ${1+"$@"} || \builtin return "$(( $? > 127 ? 2 : $? ))" ); else command grep ${1+"$@"}; fi; return ;; esac
  done
  local _cc_w _cc_m _cc_o || return 2
  \builtin unset _cc_w _cc_m _cc_o || return 2
  local +i _cc_w _cc_m _cc_o
  _cc_m= _cc_o=
  for _cc_w in ${1+"$@"}; do
    if [[ -n $_cc_o ]]; then [[ $_cc_o == -- ]] || _cc_o=; else
      case "$_cc_w" in --) _cc_o=-- ;; -[ef]|-[!-]*[ef]|--file|--regexp) _cc_o=1 ;; esac
      case "$_cc_w" in --*ignore-files*|--*hidden|--perl*|-P*|-[!-]*P*) _cc_m="$_cc_m u" ;; esac
      case "$_cc_w" in --*recursive|--dir*|-[dDrR]*|-[!-]*[rR]*) _cc_m="$_cc_m k" ;; esac
      case "$_cc_w" in --ext*|--fix*|-[EF]*|-[!-]*[EF]*) _cc_m="$_cc_m e" ;; esac
      case "$_cc_w" in --inv*|-v*|-[!-]*v*) _cc_m="$_cc_m v" ;; esac
      case "$_cc_w" in --quiet|--silent|-q*|-[!-]*q*) _cc_m="$_cc_m q" ;; esac
      case "$_cc_w" in --files-with*|-[lL]*|-[!-]*[lL]*) _cc_m="$_cc_m l" ;; esac
      case "$_cc_w" in --file|--file=*) _cc_m="$_cc_m f" ;; -f*|-[!-]*f*) [[ ${_cc_w%%f*} == *[eABCmdD]* ]] || _cc_m="$_cc_m f" ;; esac
    fi
    [[ $_cc_m == *a* ]] || case "$_cc_w" in '$'[!\\\)\|]*|*[!\\]'$'[!\\\)\|]*|*[!\\\[\(\|]'^'*) _cc_m="$_cc_m a" ;; esac
  done
  [[ $_cc_m != *v* || ! /dev/fd/1 -ef /dev/null ]] || _cc_m="$_cc_m q"
  case "$_cc_m" in *e*) _cc_m="${_cc_m//a/}" ;; esac
  case "$_cc_m" in *[uk]*) _cc_m= ;; esac
  case "$_cc_m" in *f*|*a*|*v*[ql]*|*[ql]*v*) if [[ -n ${ZSH_VERSION:-} || -n ${ZSH_EVAL_CONTEXT:-} ]]; then ( ! \builtin jobs -Z \_ 2>/dev/null; command grep ${1+"$@"} || \builtin return "$(( $? > 127 ? 2 : $? ))" ); else command grep ${1+"$@"}; fi; return ;; esac
  if [[ -x /x/claude ]]; then
    local _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare || return 2
    \builtin unset _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare || return 2
    local +i _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare
    _cc_named= _cc_tell= _cc_root= _cc_here= _cc_bare=
    for _cc_word in ${1+"$@"}; do case "$_cc_word" in *Containers*|*containers*) _cc_named=1 ;; /Users/me/Library|/Users/me/Library/|/Users/me|/Users/me/|/Users|/Users/|/private/var/me/Library|/private/var/me/Library/|/private/var/me|/private/var/me/|/private/var|/private/var/|/private|/private/|/) _cc_root=1 ;; .|./) _cc_here=1 ;; -[rR]*|-[!-]*[rR]*|--recursive|--dereference-recursive) _cc_tell=1 ;; -*) ;; *) _cc_bare=x${_cc_bare:+x} ;; esac; done
    _cc_word=
    if [[ -n $_cc_root && ( -n $_cc_here || -z $_cc_bare ) ]]; then _cc_named=1; fi
    if [[ $_cc_bare == x ]]; then _cc_here=1; fi
    if [[ -z $_cc_named ]]; then
      if [[ . -ef /Users/me/Library ]]; then set -- --exclude-dir=/Containers '--exclude-dir=/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /Users/me ]]; then set -- --exclude-dir=/Library/Containers '--exclude-dir=/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /Users ]]; then set -- --exclude-dir=/me/Library/Containers '--exclude-dir=/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private/var/me/Library ]]; then set -- --exclude-dir=/Containers '--exclude-dir=/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private/var/me ]]; then set -- --exclude-dir=/Library/Containers '--exclude-dir=/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private/var ]]; then set -- --exclude-dir=/me/Library/Containers '--exclude-dir=/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private ]]; then set -- --exclude-dir=/var/me/Library/Containers '--exclude-dir=/var/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ -n $_cc_root || . -ef / ]]; then set -- --exclude-dir=/Users/me/Library/Containers '--exclude-dir=/Users/me/Library/Group Containers' --exclude-dir=/private/var/me/Library/Containers '--exclude-dir=/private/var/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ -n $_cc_tell && ( -n $_cc_root || ( -n $_cc_here && ( . -ef /Users/me/Library || . -ef /Users/me || . -ef /Users || . -ef /private/var/me/Library || . -ef /private/var/me || . -ef /private/var || . -ef /private || . -ef / ) ) ) ]]; then _cc_word=$(printf '%s\n' 'grep: skips ~/Library/Containers and ~/Library/Group Containers (data from other apps). To search one, give its path.' >&2) || true; fi
    fi
    case "$_cc_m" in *l*) set -- -J1 --directories=read ${1+"$@"} ;; esac
  if [[ -n ${ZSH_VERSION:-} || -n ${ZSH_EVAL_CONTEXT:-} ]]; then
    ( ! \builtin jobs -Z \_ 2>/dev/null; if local +r -x BUN_ENABLE_CRASH_REPORTING 2>/dev/null; then BUN_ENABLE_CRASH_REPORTING=0; fi; ARGV0=ugrep /x/claude -G --ignore-files --hidden -I --encoding=UTF-8 --exclude-dir=.git --exclude-dir=.svn --exclude-dir=.hg --exclude-dir=.bzr --exclude-dir=.jj --exclude-dir=.sl ${1+"$@"} || \builtin return "$(( $? > 127 ? 2 : $? ))" )
  elif [[ "$OSTYPE" == "msys" ]] || [[ "$OSTYPE" == "cygwin" ]] || [[ "$OSTYPE" == "win32" ]]; then
    ARGV0=ugrep /x/claude -G --ignore-files --hidden -I --encoding=UTF-8 --exclude-dir=.git --exclude-dir=.svn --exclude-dir=.hg --exclude-dir=.bzr --exclude-dir=.jj --exclude-dir=.sl ${1+"$@"}
  else
    (if local +r -x BUN_ENABLE_CRASH_REPORTING 2>/dev/null; then BUN_ENABLE_CRASH_REPORTING=0; fi; exec -a ugrep /x/claude -G --ignore-files --hidden -I --encoding=UTF-8 --exclude-dir=.git --exclude-dir=.svn --exclude-dir=.hg --exclude-dir=.bzr --exclude-dir=.jj --exclude-dir=.sl ${1+"$@"})
  fi
  elif [[ -x /Users/me/.local/bin/claude ]]; then
    local _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare || return 2
    \builtin unset _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare || return 2
    local +i _cc_word _cc_named _cc_tell _cc_root _cc_here _cc_bare
    _cc_named= _cc_tell= _cc_root= _cc_here= _cc_bare=
    for _cc_word in ${1+"$@"}; do case "$_cc_word" in *Containers*|*containers*) _cc_named=1 ;; /Users/me/Library|/Users/me/Library/|/Users/me|/Users/me/|/Users|/Users/|/private/var/me/Library|/private/var/me/Library/|/private/var/me|/private/var/me/|/private/var|/private/var/|/private|/private/|/) _cc_root=1 ;; .|./) _cc_here=1 ;; -[rR]*|-[!-]*[rR]*|--recursive|--dereference-recursive) _cc_tell=1 ;; -*) ;; *) _cc_bare=x${_cc_bare:+x} ;; esac; done
    _cc_word=
    if [[ -n $_cc_root && ( -n $_cc_here || -z $_cc_bare ) ]]; then _cc_named=1; fi
    if [[ $_cc_bare == x ]]; then _cc_here=1; fi
    if [[ -z $_cc_named ]]; then
      if [[ . -ef /Users/me/Library ]]; then set -- --exclude-dir=/Containers '--exclude-dir=/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /Users/me ]]; then set -- --exclude-dir=/Library/Containers '--exclude-dir=/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /Users ]]; then set -- --exclude-dir=/me/Library/Containers '--exclude-dir=/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private/var/me/Library ]]; then set -- --exclude-dir=/Containers '--exclude-dir=/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private/var/me ]]; then set -- --exclude-dir=/Library/Containers '--exclude-dir=/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private/var ]]; then set -- --exclude-dir=/me/Library/Containers '--exclude-dir=/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ . -ef /private ]]; then set -- --exclude-dir=/var/me/Library/Containers '--exclude-dir=/var/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ -n $_cc_root || . -ef / ]]; then set -- --exclude-dir=/Users/me/Library/Containers '--exclude-dir=/Users/me/Library/Group Containers' --exclude-dir=/private/var/me/Library/Containers '--exclude-dir=/private/var/me/Library/Group Containers' ${1+"$@"}; fi
      if [[ -n $_cc_tell && ( -n $_cc_root || ( -n $_cc_here && ( . -ef /Users/me/Library || . -ef /Users/me || . -ef /Users || . -ef /private/var/me/Library || . -ef /private/var/me || . -ef /private/var || . -ef /private || . -ef / ) ) ) ]]; then _cc_word=$(printf '%s\n' 'grep: skips ~/Library/Containers and ~/Library/Group Containers (data from other apps). To search one, give its path.' >&2) || true; fi
    fi
    case "$_cc_m" in *l*) set -- -J1 --directories=read ${1+"$@"} ;; esac
  if [[ -n ${ZSH_VERSION:-} || -n ${ZSH_EVAL_CONTEXT:-} ]]; then
    ( ! \builtin jobs -Z \_ 2>/dev/null; if local +r -x BUN_ENABLE_CRASH_REPORTING 2>/dev/null; then BUN_ENABLE_CRASH_REPORTING=0; fi; ARGV0=ugrep /Users/me/.local/bin/claude -G --ignore-files --hidden -I --encoding=UTF-8 --exclude-dir=.git --exclude-dir=.svn --exclude-dir=.hg --exclude-dir=.bzr --exclude-dir=.jj --exclude-dir=.sl ${1+"$@"} || \builtin return "$(( $? > 127 ? 2 : $? ))" )
  elif [[ "$OSTYPE" == "msys" ]] || [[ "$OSTYPE" == "cygwin" ]] || [[ "$OSTYPE" == "win32" ]]; then
    ARGV0=ugrep /Users/me/.local/bin/claude -G --ignore-files --hidden -I --encoding=UTF-8 --exclude-dir=.git --exclude-dir=.svn --exclude-dir=.hg --exclude-dir=.bzr --exclude-dir=.jj --exclude-dir=.sl ${1+"$@"}
  else
    (if local +r -x BUN_ENABLE_CRASH_REPORTING 2>/dev/null; then BUN_ENABLE_CRASH_REPORTING=0; fi; exec -a ugrep /Users/me/.local/bin/claude -G --ignore-files --hidden -I --encoding=UTF-8 --exclude-dir=.git --exclude-dir=.svn --exclude-dir=.hg --exclude-dir=.bzr --exclude-dir=.jj --exclude-dir=.sl ${1+"$@"})
  fi
  else if [[ -n ${ZSH_VERSION:-} || -n ${ZSH_EVAL_CONTEXT:-} ]]; then ( ! \builtin jobs -Z \_ 2>/dev/null; command grep ${1+"$@"} || \builtin return "$(( $? > 127 ? 2 : $? ))" ); else command grep ${1+"$@"}; fi; fi
}
