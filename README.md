# gcsift

**A modern, command-line replacement for [GCViewer](https://github.com/chewiebug/GCViewer), written in Rust.**

gcsift reads JVM garbage collection logs and tells you whether GC caused a problem, which event did it, and whether your tuning change helped.

> **Status: early development.** `gcsift report` (text, JSON and HTML), `gcsift check` and `gcsift compare` work for every collector of the JDK that frees memory: G1, Parallel, Serial, ZGC and Shenandoah (both with one or two generations).
>
> Log ZGC and Shenandoah with `-Xlog:gc*`. With only `-Xlog:gc`, ZGC logs no pauses and no allocation rate, just collections and the waits of single threads (stalls). Shenandoah then logs its pauses, but not how much it slowed down threads that allocate (pacing).
>
> Not supported: Epsilon, which never collects, CMS, which JDK 14 removed, and logs of JDK 8.

## What it does

- Text, JSON and self-contained HTML reports
- G1, Parallel, Serial, ZGC and Shenandoah
- Runs locally: no uploads, no JVM, no GUI

It reads the unified log format from JDK 9 and later. For JDK 8 logs, keep using GCViewer.

## Credits

Log format knowledge is being ported from Microsoft's [GCToolKit](https://github.com/microsoft/gctoolkit) (MIT). gcsift is an independent project, not affiliated with GCViewer or Microsoft, and contains no GCViewer code.

## License

[MIT](LICENSE)
