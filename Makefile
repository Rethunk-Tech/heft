PREFIX ?= $(HOME)/.local

ifeq ($(PREFIX),$(HOME)/.local)
FISH_DIR ?= $(HOME)/.config/fish/completions
else
FISH_DIR ?= $(PREFIX)/share/fish/vendor_completions.d
endif

.PHONY: install
install:
	cargo build --release --locked
	install -Dm755 target/release/heft $(PREFIX)/bin/heft
	# build.rs writes assets under a hashed OUT_DIR; take the newest heft.1 so a stale crate dir is not used.
	assets=$$(dirname "$$(find target/release/build -name heft.1 -printf '%T@ %p\n' | sort -rn | head -1 | cut -d' ' -f2-)") && \
	install -Dm644 "$$assets/heft.bash" $(PREFIX)/share/bash-completion/completions/heft && \
	install -Dm644 "$$assets/_heft" $(PREFIX)/share/zsh/site-functions/_heft && \
	install -Dm644 "$$assets/heft.fish" $(FISH_DIR)/heft.fish && \
	install -Dm644 "$$assets/heft.1" $(PREFIX)/share/man/man1/heft.1
