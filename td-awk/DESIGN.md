# td-awk

The system image supplies `awk` for development shells. The boot scripts
continue to use the tested grep and sed predicates. No build step needs
a host awk to run the image's programs.

The no_std library parses a UTF-8 program into a flat list of nodes.
Program identifiers borrow the source. The caller supplies a budget,
environment entries, input records and an output sink. A machine runs
BEGIN once, handles newline-delimited records in order and runs END
even after exit. Records and fields are bytes. Length and substring
positions count bytes, including when a fold divides a UTF-8 character.
Regular expressions use td-regex's C-locale ERE engine, shared with
td-txt.

The CLI accepts `-F`, `-v name=value`, an inline program or `-f file`,
and input files, `-` and assignments. The supported language includes
patterns with optional actions, BEGIN and END, print, scalar variables,
single-subscript arrays, fields, scalar functions, if, while, C-style
for, break, continue, next, return and exit. Built-ins are length, int,
substr, index, tolower, toupper, sub and gsub. The machine supplies
FS, OFS, ORS, NF, NR, FNR, FILENAME and ENVIRON.

This is a subset of AWK. It omits printf, output redirection, pipes,
system, getline, range patterns, array iteration, array parameters,
configurable record splitting, locale support and custom number formats.
Numbers use f64 and Rust decimal display. Programs and command-line
arguments must be UTF-8. Unsupported syntax can overlap supported
expressions, so use scripts within this subset.

Parsing and evaluation each limit nesting to 64. The CLI supplies
128 MiB for interpreter storage via td-alloc. This excludes td-regex
internals, process arguments and standard I/O buffers. As in td-txt,
the CLI reserves a 256 MiB thread stack for td-regex's recursive
matcher. Library callers should provide the same headroom. Scripts control
loop counts. The interpreter provides no execution time limit. Errors
produce a diagnostic and status 2. Output already delivered stays visible.
