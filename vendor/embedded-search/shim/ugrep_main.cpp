// ugrep.cpp is compiled with -Dmain=ugrep_main (on Windows -Dwmain=ugrep_wmain,
// its UTF-16 entry point); this hands that entry point to Rust under C linkage.
// The streams are flushed before returning: Rust's exit on Windows is
// ExitProcess, which does not flush the C runtime's buffers.
#include <cstdio>
#include <iostream>

#ifdef _WIN32
int ugrep_wmain(int argc, const wchar_t **wargv);

extern "C" int claude_es_ugrep_wmain(int argc, const wchar_t **wargv)
{
  int status = ugrep_wmain(argc, wargv);
  std::cout.flush();
  std::fflush(NULL);
  return status;
}
#else
int ugrep_main(int argc, const char **argv);

extern "C" int claude_es_ugrep_main(int argc, const char **argv)
{
  int status = ugrep_main(argc, argv);
  std::cout.flush();
  std::fflush(NULL);
  return status;
}
#endif
