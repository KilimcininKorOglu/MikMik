# Check for rg availability
if ! 'hash' rg 2>/dev/null && ! 'typeset' -f rg >/dev/null 2>&1; then
  function rg {
  if [[ -x 'C:\Program Files\claude.exe' ]]; then
  ARGV0=rg 'C:\Program Files\claude.exe' ${1+"$@"}
  elif [[ -x /c/Users/me/.local/bin/claude.exe ]]; then
  ARGV0=rg /c/Users/me/.local/bin/claude.exe ${1+"$@"}
  else command rg ${1+"$@"}; fi
}
fi
