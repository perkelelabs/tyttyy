# 0006. tyttyy brings its own ConPTY on Windows

Status: accepted.

## Context

The ConPTY of Windows 10.0.26100 drops sixel images and kitty graphics, moves OSC 7501 reports before
the text that came first, and counts the width of each code point of an emoji. Microsoft publishes a
newer ConPTY as the NuGet package `Microsoft.Windows.Console.ConPTY`, which does not have these
errors. `pytty` uses it for its own tabs.

## Decision

- `tyttyy.exe` comes with the unmodified `conpty.dll` and `OpenConsole.exe` of the package. The version
  and the SHA-256 are in `third_party/conpty/package`.
- The files are in `tyttyy-conpty\<version>\` next to `tyttyy.exe`. The program has the version as a
  constant and loads the DLL only from the absolute path of that folder.
- When a file is missing or the package does not work, the session uses the ConPTY of Windows and
  writes one line to `holder.log`.
- With the package, the screen of the holder has mode 2027 (grapheme clusters) as its default, because
  the cursor of the console and that of the snapshot must be at the same place.
- No setting and no environment variable selects the ConPTY. An ordinary program could use it to
  make an elevated `tyttyy` load a DLL.

## Considered Options

- **The files directly next to `tyttyy.exe`, as in `pytty`.** Rejected: `%USERPROFILE%\.local\bin` is on
  `PATH` and other programs use it. An update must also replace files that running holders use.
- **The files inside `tyttyy.exe`.** Rejected: `tyttyy` must then write a DLL and a program to a folder at
  run time. Antivirus programs can stop this, and an elevated `tyttyy` must make sure that no
  ordinary program changed the files.
- **The `conpty.dll` in the folder of `pytty`.** Rejected: `tyttyy` also runs without `pytty`, for example
  through `listen` or SSH.

## Consequences

- An update adds a folder and changes no file that is in use. A running holder keeps the folder of
  its version, and a later install removes it.
- The ConPTY asks the terminal `ESC[c` at its start. The holder answers when no writer is attached. The
  program starts also without an answer.
- `OpenConsole.exe` keeps the output pipe open for 0.6 s to 0.9 s after the end of the program. So the
  holder records the exit after 100 ms without output, and does not wait for the end of the pipe.
