# ConPTY of Microsoft

`tyttyy.exe` uses `conpty.dll` and `OpenConsole.exe` from the NuGet package
[Microsoft.Windows.Console.ConPTY](https://www.nuget.org/packages/Microsoft.Windows.Console.ConPTY)
(ADR 0006). The files are not in this repository. `scripts/fetch-conpty.sh` downloads the package
and examines its SHA-256.

- `package`: the version and the SHA-256 of the package. `scripts/fetch-conpty.sh` and
  `src/conpty.rs` read it.
- `LICENSE.txt`: the MIT license, from `LICENSE` of https://github.com/microsoft/terminal. The
  package names this license but does not contain its text.

## Change the version

1. Change the two lines of `package`. To get the SHA-256, download
   `https://api.nuget.org/v3-flatcontainer/microsoft.windows.console.conpty/<version>/microsoft.windows.console.conpty.<version>.nupkg`
   and run `sha256sum` on it.
2. Run `just windows test` in WSL.
3. Use the same version in `apps/windows/scripts/fetch-conpty.sh` of pytty.
