# gcsift

**A modern, command-line replacement for [GCViewer](https://github.com/chewiebug/GCViewer), written in Rust.**

gcsift reads JVM garbage collection logs and tells you whether GC caused a problem, which event did it, and whether your tuning change helped.

> **Status: early development.** `gcsift report` works for G1 logs. The rest is planned.

## Planned for the first version

- Text, JSON and self-contained HTML reports
- `check`: fail a CI build when pauses exceed your limits
- `compare`: before and after a tuning change
- G1, Parallel, Serial, ZGC (including generational) and Shenandoah
- Runs locally: no uploads, no JVM, no GUI

It will read the unified log format from JDK 9 and later. For JDK 8 logs, keep using GCViewer.

## Credits

Log format knowledge is being ported from Microsoft's [GCToolKit](https://github.com/microsoft/gctoolkit) (MIT). gcsift is an independent project, not affiliated with GCViewer or Microsoft, and contains no GCViewer code.

## License

[MIT](LICENSE)
