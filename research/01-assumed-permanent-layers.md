# Research note 01 — Parts of software assumed never to change

*Compiled 2026-11-28. A first-pass literature survey to find redesign candidates.*

## Framing
- Lehman's first law ("continuing change") is one of only two laws that empirical studies of open-source projects confirm outright (Xie, Chen, Neamtiu, JSEP 2013). Application code always changes.
- The *substrate* underneath it is treated as fixed: compatibility promises (Linux's "we don't break userspace"), ossification by third parties, and the "hardware lottery" (Hooker, CACM 2021) all freeze the layers that everything else depends on.
- Pike, "Systems Software Research is Irrelevant" (2000): the cost of replacing whole stacks pushes research toward measuring and tweaking, not replacing.

## Layers treated as permanent, and the research questioning them

| Layer | Default assumption | Key research | Status / evidence |
|---|---|---|---|
| Process model | fork()/exec() | Baumann et al., "A fork() in the road", HotOS 2019 | Argues fork is a 1970s hack that is now a liability; posix_spawn and others are the alternatives |
| OS API | POSIX | Atlidakis et al., EuroSys 2016 | New abstractions are replacing POSIX on Android, macOS and Ubuntu, but each OS is going its own way, with no shared new standard |
| OS structure | Shared-memory monolithic kernel | Baumann et al., "Your computer is already a distributed system", HotOS 2009 (Barrelfish) | Multikernel / message passing; never reached the mainstream |
| OS state | Ad-hoc kernel data structures | DBOS (Cafarella, Stonebraker, Zaharia et al., VLDB 2020/2021; CIDR 2022) | OS state stored as database tables; now a commercial company |
| Storage backend | Build on a local filesystem | Aghayev et al., Ceph BlueStore, SOSP 2019 | Raw-device backend matured in about 2 years, compared with 10 years on filesystems; about 70% of production users adopted it |
| Language–hardware contract | C as "portable assembly" | Chisnall, "C Is Not a Low-Level Language", ACM Queue 2018 | CPUs and compilers bend over backwards to look like a fast PDP-11 |
| Memory safety | Pointers are raw integers | CHERI / Arm Morello, CHERIoT (Watson et al., IEEE S&P 2024) | More than 100 million lines of code ported; safety needs only modest code changes plus recompiling |
| Transport | TCP is the transport layer | Protocol-ossification literature; QUIC (RFC 9000) | QUIC encrypts its headers so middleboxes can't freeze it |
| Shell | POSIX sh | Greenberg, Kallas, Vasilakis, HotOS 2021 (PaSh, POSH) | Widely disliked yet persistent; recent work speeds it up and checks it without replacing it |
| Terminal | VT100 / xterm escape sequences | (practitioner sources, LWN) | xterm is the de facto standard; protocol dates from 1978 |
| Code representation | Source = text files, plus builds | Unison (content-addressed AST); Mokhov et al., "Build Systems à la Carte", ICFP 2018 | No builds, safe renames; niche so far |
| Dependency trust | Install whatever the registry serves | Zimmermann et al., USENIX Security 2019 (npm) | On average 79 transitive packages and 39 maintainers trusted; up to 40% of packages depend on known-vulnerable code |
| Time representation | 32-bit time_t | Y2038 literature | Embedded and rarely updated systems most at risk |
| Business logic | COBOL on mainframes | Industry estimates (~220B lines in use) | "No business case to replace"; skills retiring |
| App data ownership | Server holds the primary copy | Kleppmann et al., "Local-first software", Onward! 2019 | CRDT-based; growing ecosystem |
| Data model | Relational / SQL | Stonebraker & Pavlo, "What Goes Around Comes Around… And Around", SIGMOD Rec. 2024 | **Counterexample**: every challenger has lost; SQL absorbs their ideas |

## Patterns to carry forward
1. **Successful redesigns keep the old interface at the edge and swap out what sits beneath it.** QUIC runs over UDP, BlueStore takes the raw device behind the same RADOS API, and CHERI needs only a recompile.
2. **Interface vs. implementation.** The frozen part is usually the *contract* with millions of dependents, not the code behind it.
3. **What freezes things: whoever can observe them.** Anything visible gets relied on (middleboxes, xterm quirks, Hyrum's law). Anti-ossification design (encrypting, greasing) is a reusable technique.
4. **Watch for the relational trap.** Some "frozen" layers are stable because they are good, not because they are stuck.

## Sources
- https://www.microsoft.com/en-us/research/publication/a-fork-in-the-road
- https://vatlidak.github.io/resources/posix_eurosys16.pdf
- https://www.usenix.org/legacy/events/hotos09/tech/full_papers/baumann/baumann_html/
- https://ar5iv.labs.arxiv.org/html/2007.11112 ; https://vldb.org/cidrdb/2022/a-progress-report-on-dbos-a-database-oriented-operating-system.html
- https://pdl.cmu.edu/PDL-FTP/Storage/ceph-exp-sosp19_abs.shtml
- https://queue.acm.org/detail.cfm?id=3212479
- https://www.cl.cam.ac.uk/research/security/ctsrd/pdfs/20240419-ieeesp-cheri-memory-safety.pdf
- https://en.wikipedia.org/wiki/Protocol_ossification
- https://mgree.github.io/papers/hotos2021_shell.pdf ; https://arxiv.org/pdf/2109.11016
- https://lwn.net/Articles/750581/
- https://www.unison-lang.org/learn/the-big-idea/ ; https://www.microsoft.com/en-us/research/publication/build-systems-la-carte
- https://usenix.org/conference/usenixsecurity19/presentation/zimmerman
- https://en.wikipedia.org/wiki/Year_2038_problem
- https://thenewstack.io/cobol-everywhere-will-maintain/
- https://inkandswitch.com/local-first/
- https://db.cs.cmu.edu/papers/2024/whatgoesaround-sigmodrec2024.pdf
- https://cacm.acm.org/magazines/2021/12/256929-the-hardware-lottery/fulltext
- https://inf.ufes.br/~raulh/ufes/teaching/courses/sc/texts/utah200.pdf
- https://www.cs.kent.edu/~jmaletic/cs63902/Papers/jsme11neamtiu.pdf
