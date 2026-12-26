# gcsift

**A modern, command-line replacement for [GCViewer](https://github.com/chewiebug/GCViewer), written in Rust.**

gcsift reads JVM garbage collection logs and tells you whether GC caused a problem, which event did it, and whether your tuning change helped.

> **Status: early development.** `gcsift report` (text, JSON and HTML), `gcsift check` and `gcsift compare` work for logs of G1, Parallel, Serial and ZGC (with one or two generations). The rest is planned.
>
> Log ZGC with `-Xlog:gc*`. With only `-Xlog:gc`, it logs no pauses and no allocation rate, just collections and the waits of single threads (stalls).

## Planned for the first version

- Text, JSON and self-contained HTML reports
- G1, Parallel, Serial, ZGC (including generational) and Shenandoah
- Runs locally: no uploads, no JVM, no GUI

It will read the unified log format from JDK 9 and later. For JDK 8 logs, keep using GCViewer.

## Credits

Log format knowledge is being ported from Microsoft's [GCToolKit](https://github.com/microsoft/gctoolkit) (MIT). gcsift is an independent project, not affiliated with GCViewer or Microsoft, and contains no GCViewer code.

## License

[MIT](LICENSE)
