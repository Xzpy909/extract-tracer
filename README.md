# extract-tracer

A Rust library that writes the files of an archive to a folder, without ever writing outside of it.

[archive-tracer](https://github.com/Xzpy909/archive-tracer) and
[taf-tracer](https://github.com/Xzpy909/taf-tracer) both use it to unpack archives. They read the
archives, and this library does everything on the disk, so that it is only written and fixed once.
Programs use it through those two, and do not need it directly.

## What it does

- Names such as `../x` and links of the archive cannot lead out of the folder. Links that were in the
  folder before are not followed either.
- A file that was there before is only replaced when the new one is complete. If the archive turns
  out to be damaged, the old file is still there.
- The program decides what happens to files that are there already: stop, skip, replace, or keep
  both. It can decide for all of them, or for each one.
- It can go on after a damaged file, and lists all of them at the end.
- It tells how far it is, and can be stopped at any time. Files that are not complete are removed.
  A large file is called `.part` until it is complete, in case the program ends before that.
- Names that Windows does not allow get a similar one there: `Track 1: Harbor` becomes
  `Track 1： Harbor`.
- Can give all files the mark that Windows gives to downloads, so that it still warns about them.
- Names that Windows or macOS cannot tell apart, such as `Readme` and `README`, do not replace each
  other. If links are not allowed, the rest is still unpacked.
- Small files are written several at a time, because making a file takes long on Windows.
- Keeps the times of files and folders, the permissions of Unix, and the attributes of Windows.

## Status

The interface can still change. The library needs Rust 1.88, and no other libraries. It has no
`unsafe` code.
