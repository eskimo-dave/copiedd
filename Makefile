PREFIX ?= /usr
DESTDIR ?=

all:
	cargo build --release

install:
	test -x target/release/copiedd || { echo "run 'cargo build --release' first"; exit 1; }
	install -Dm755 target/release/copiedd $(DESTDIR)$(PREFIX)/bin/copiedd
	install -Dm644 packaging/org.copiedd.policy $(DESTDIR)/usr/share/polkit-1/actions/org.copiedd.policy
	install -Dm644 packaging/copiedd.desktop $(DESTDIR)/usr/share/applications/copiedd.desktop

uninstall:
	rm -f $(DESTDIR)$(PREFIX)/bin/copiedd
	rm -f $(DESTDIR)/usr/share/polkit-1/actions/org.copiedd.policy
	rm -f $(DESTDIR)/usr/share/applications/copiedd.desktop

.PHONY: all install uninstall
