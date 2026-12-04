"""Stage Voidcrew's browser panel in the compiled reboot fixture's directory."""
import argparse
import shutil
from pathlib import Path


def prepare(source, bundles, destination):
    html = (source / "tgui.html").read_text(encoding="utf8")
    helpers = (source / "helpers.min.js").read_text(encoding="utf8")
    styles = (source / "ntos-error.min.css").read_text(encoding="utf8")
    observe = """<script>
    let mounted = false;
    const timer = setInterval(() => {
        if (!mounted && document.querySelector('#react-root > *')) {
            mounted = true;
            Byond.sendMessage('fixture/mounted');
        }
        if (document.body.innerText.includes('Native round ROUNDNUMBER chat')) {
            clearInterval(timer);
            Byond.sendMessage('fixture/chat/ROUNDNUMBER');
        }
    }, 200);
    </script>"""
    for placeholder, value in {
        "[tgui:windowId]": "browseroutput",
        "[tgui:strictMode]": "1",
        "<!-- tgui:helpers -->": f"<script>{helpers}</script>",
        "<!-- tgui:ntos-error -->": f"<style>{styles}</style>",
        "<!-- tgui:inline-js -->": observe,
        "<!-- tgui:assets -->": """<script>
        Byond.loadCss('tgui-panel.bundle.css', true);
        Byond.loadJs('tgui-panel.bundle.js', true);
        </script>""",
    }.items():
        if html.count(placeholder) != 1:
            raise ValueError(f"expected one {placeholder}")
        html = html.replace(placeholder, value)
    (destination / "panel.html").write_text(html, encoding="utf8")
    for name in ("tgui-panel.bundle.css", "tgui-panel.bundle.js"):
        shutil.copyfile(bundles / name, destination / name)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="game tgui/public")
    parser.add_argument("bundles", type=Path, help="built tgui/public")
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    prepare(args.source, args.bundles, args.destination)
