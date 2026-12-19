# Static musl builder for pyttyd (extends localhost/pytty-linux:dev which ships Zig 0.16).
FROM localhost/pytty-linux:dev

RUN rustup target add x86_64-unknown-linux-musl

RUN printf '#!/bin/sh\nexec zig cc -target x86_64-linux-musl "$@"\n' > /usr/local/bin/zig-musl-cc \
    && chmod 0755 /usr/local/bin/zig-musl-cc

ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=zig-musl-cc \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C link-self-contained=no" \
    CC_x86_64_unknown_linux_musl=zig-musl-cc \
    AR_x86_64_unknown_linux_musl="zig ar"
