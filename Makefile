SHELL := /bin/bash
VERSION := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
ARCH ?= $(shell dpkg --print-architecture 2>/dev/null || echo amd64)
STAGE := build/deb
DIST := dist
# sccache is often present in the environment without being installed; a
# missing wrapper fails every cargo invocation with "could not execute process".
ifneq (,$(findstring sccache,$(RUSTC_WRAPPER)))
ifeq (,$(shell command -v sccache 2>/dev/null))
export RUSTC_WRAPPER :=
$(info note: sccache is not installed; building without it)
endif
endif

.PHONY: release plugins check check-licenses deb clean

release:
	cargo build --release --workspace

plugins: release
	python3 scripts/stage-plugins.py --target-dir target/release --out build/plugins

check: release
	desktop-file-validate packaging/aether.desktop
	appstreamcli validate --no-net packaging/aether.metainfo.xml

check-licenses:
	python3 scripts/check-license-bundles.py --check-recipes --check-generated
	@# CI has no dist/ artifacts; only fail when a stale deb is sitting there.
	@if ls "$(DIST)"/*.deb >/dev/null 2>&1; then \
		test -f "$(DIST)/aether_$(VERSION)_$(ARCH).deb" || { \
			echo "stale $(DIST) artifacts: no aether_$(VERSION)_$(ARCH).deb; run make deb"; exit 1; }; \
		python3 scripts/check-license-bundles.py "$(DIST)/aether_$(VERSION)_$(ARCH).deb"; \
	else \
		echo "no packages in $(DIST); skipping package license check"; \
	fi

deb: release plugins
	rm -rf "$(STAGE)"
	@# /usr/bin holds the verified launcher; the programs themselves live in
	@# /usr/lib/aether/seed and are replaced by user-space copies on update, so
	@# an update needs no root and therefore no authorization prompt.
	for name in aether aether-cli aether-daemon aether-native-host; do \
		install -Dm755 target/release/aether-launcher "$(STAGE)/usr/bin/$$name"; \
	done
	install -Dm755 target/release/aether "$(STAGE)/usr/lib/aether/seed/aether"
	install -Dm755 target/release/aether-cli "$(STAGE)/usr/lib/aether/seed/aether-cli"
	install -Dm755 target/release/aether-daemon "$(STAGE)/usr/lib/aether/seed/aether-daemon"
	install -Dm755 target/release/aether-native-host "$(STAGE)/usr/lib/aether/seed/aether-native-host"
	printf '%s\n' "$(VERSION)" > "$(STAGE)/usr/lib/aether/seed/version"
	chmod 644 "$(STAGE)/usr/lib/aether/seed/version"
	install -Dm644 packaging/aether-url-handler.desktop \
		"$(STAGE)/usr/share/applications/aether-url-handler.desktop"
	install -d "$(STAGE)/usr/share/aether/native-messaging"
	install -m644 packaging/native-messaging/*.json \
		"$(STAGE)/usr/share/aether/native-messaging/"
	install -Dm755 scripts/install-native-messaging.sh \
		"$(STAGE)/usr/bin/aether-install-native-messaging"
	install -Dm644 packaging/aether-daemon.service \
		"$(STAGE)/usr/lib/systemd/user/aether-daemon.service"
	install -Dm644 packaging/daemon.env.example \
		"$(STAGE)/usr/share/doc/aether/daemon.env.example"
	install -Dm644 packaging/aether.desktop "$(STAGE)/usr/share/applications/aether.desktop"
	install -Dm644 packaging/aether.metainfo.xml "$(STAGE)/usr/share/metainfo/io.github.pengtang1024.Aether.metainfo.xml"
	for size in 32 48 64 128 256 512; do \
		install -Dm644 "assets/logo-icon-$$size.png" \
			"$(STAGE)/usr/share/icons/hicolor/$${size}x$${size}/apps/aether.png"; \
	done
	install -Dm644 packaging/debian/copyright "$(STAGE)/usr/share/doc/aether/copyright"
	install -Dm644 THIRD_PARTY_NOTICES.md "$(STAGE)/usr/share/doc/aether/THIRD_PARTY_NOTICES.md"
	install -Dm644 THIRD_PARTY_LICENSES.md "$(STAGE)/usr/share/doc/aether/THIRD_PARTY_LICENSES.md"
	install -d "$(STAGE)/usr/share/doc/aether/licenses"
	install -Dm644 LICENSES/* "$(STAGE)/usr/share/doc/aether/licenses/"
	install -d "$(STAGE)/usr/lib/aether/plugins"
	cp -a build/plugins/. "$(STAGE)/usr/lib/aether/plugins/"
	mkdir -p "$(STAGE)/DEBIAN" "$(DIST)"
	install -Dm755 packaging/debian/postinst "$(STAGE)/DEBIAN/postinst"
	@GLIBC="$$(objdump -T target/release/aether 2>/dev/null | grep -o 'GLIBC_[0-9.]*' | sort -V | tail -1 | sed 's/GLIBC_//')"; \
	test -n "$$GLIBC" || { echo "ERROR: cannot determine required GLIBC from target/release/aether (is the binary built?)"; exit 1; }; \
	sed -e "s/@VERSION@/$(VERSION)/" \
	    -e "s/@ARCH@/$(ARCH)/" \
	    -e "s/@LIBC@/$$GLIBC/" \
	    -e "s/@SIZE@/$$(du -sk "$(STAGE)/usr" | cut -f1)/" \
	    packaging/debian/control.in > "$(STAGE)/DEBIAN/control"
	dpkg-deb --build --root-owner-group "$(STAGE)" "$(DIST)/aether_$(VERSION)_$(ARCH).deb"

clean:
	rm -rf build dist
