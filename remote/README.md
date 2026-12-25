# Compiling on another computer

`remote-cargo` compiles a Rust project on another Ubuntu computer, so that the workstation stays free. It is a script that
works by itself: the service does not know about it yet. It is a first piece of the helper computers in the design.

```
install -m755 remote/remote-cargo ~/.local/bin/
remote-cargo --setup you@box                 # once, in a terminal
remote-cargo --status                        # what is there: Rust, C++, Python, free memory, load
remote-cargo build --release                 # in a folder of the project, like cargo
target/remote/box/release/my-program         # what was built is copied back
remote-cargo test                            # runs there
```

**What it needs there:** an account that you can reach over SSH, a C++ compiler, Python 3, `rsync`, `curl`, `make` and
`pkg-config`, and the version of Rust that is used here. `--setup` installs what is missing: packages with `apt-get`,
and Rust with `rustup` in the home folder of the account, without administrator rights. CUDA is not needed. Crates that
need it do not compile there unless somebody has installed it, and `--status` tells whether it is there.

**Passwords.** `--setup` first installs your public SSH key, for which it asks for the password of the account. If packages
are missing it then uses `sudo`, or `su` with the password of root if the account may not use `sudo`. You type passwords
into the terminal, for `ssh`, `sudo` or `su` themselves. The script never sees or stores them, and later calls use only
the key. The other computer gets no key to this one.

**What is sent:** the files that git knows, as they are now, also without a commit. Of the files that git does not know
only `*.rs`, `Cargo.toml` and `Cargo.lock` go, and the others are named, because they may be private. `--also FILE` sends one more.
Ignored files never go by themselves. Dependencies by path must be inside the repository; others are downloaded there.

**Worth knowing**

- The copy and its `target` stay in `~/.cache/remote-cargo/` there, so the next build compiles only what changed.
  `--clean` deletes them.
- Changes are found by content and not by time, because the clocks of two computers differ.
- Ctrl-C, and a lost connection, also end the compiler there.
- `RUSTFLAGS`, `CARGO_INCREMENTAL`, `CARGO_BUILD_JOBS` and `CARGO_PROFILE_...` count there too, and no other variables.
- A program that was built on a newer Ubuntu may need a newer C library than this computer has. This is checked after
  copying. `-C target-cpu=native` means the other processor, which is told too.
- A build runs code of the project and its dependencies there. The other computer should hold nothing private.

`remote/test` tests all this in a few seconds without another computer, except what needs a password.
