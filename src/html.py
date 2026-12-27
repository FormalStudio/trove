"""Render one local document to a private, file-only WebKitGTK print job."""
import os
import pathlib
import resource
import stat
import sys

limit = 4 * 1024 * 1024
fd = os.open(sys.argv[1], os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
with os.fdopen(fd, "rb") as source:
    info = os.fstat(fd)
    if not stat.S_ISREG(info.st_mode) or info.st_size > limit:
        sys.exit(1)
    data = source.read(limit + 1)
if len(data) > limit:
    sys.exit(1)

try:
    import gi
    gi.require_version("WebKit2", "4.1")
    from gi.repository import WebKit2 as W, Gtk, GLib
except (ImportError, ValueError):
    sys.exit(78)

resource.setrlimit(resource.RLIMIT_FSIZE, (32 << 20, 32 << 20))
context = W.WebContext.new_ephemeral()
context.get_website_data_manager().set_network_proxy_settings(
    W.NetworkProxyMode.CUSTOM, W.NetworkProxySettings.new("http://127.0.0.1:0", None))
window = Gtk.OffscreenWindow()
view = W.WebView.new_with_context(context)
prefs = view.get_settings()
prefs.set_enable_javascript(False)
prefs.set_enable_dns_prefetching(False)
prefs.set_enable_html5_local_storage(False)
prefs.set_print_backgrounds(True)
window.add(view)
window.set_default_size(960, 720)

def policy(view, decision, kind):
    if kind == W.PolicyDecisionType.RESPONSE:
        return False
    if (kind == W.PolicyDecisionType.NAVIGATION_ACTION and
            decision.get_navigation_action().get_request().get_uri() == "about:blank"):
        return False
    decision.ignore()
    return True

job = W.PrintOperation.new(view)
settings = Gtk.PrintSettings.new()
settings.set_printer("Print to File")
settings.set("output-uri", pathlib.Path(sys.argv[2]).absolute().as_uri())
settings.set("output-file-format", "pdf")
job.set_print_settings(settings)
failed = False

def fail(*args):
    global failed
    failed = True
    Gtk.main_quit()

def loaded(view, event):
    if event == W.LoadEvent.FINISHED:
        job.print_()

job.connect("failed", fail)
job.connect("finished", lambda op: Gtk.main_quit())
view.connect("decide-policy", policy)
view.connect("load-failed", fail)
view.connect("load-changed", loaded)
window.show_all()
policy_meta = """<meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src data:; style-src 'unsafe-inline'; font-src data:; base-uri 'none'; form-action 'none'">"""
source = data.decode("utf-8-sig", "replace")
view.load_bytes(GLib.Bytes.new(("<!doctype html>" + policy_meta + source).encode()), "text/html", "UTF-8", None)
Gtk.main()
sys.exit(int(failed))
