from html import escape
from pathlib import Path
import re
import sys


def main(logo_path, landing_path, motd_path):
    logo = logo_path.read_text(encoding="utf-8").rstrip("\n")
    landing = landing_path.read_text(encoding="utf-8")
    landing = landing.replace("<title>Tezuka", "<title>ZEFIR", 1)
    landing = landing.replace(
        'href="https://github.com/F5OEO/tezuka_fw" class="logo-link"',
        'href="https://github.com/momclosethedoor/tezuka_fw_ext" class="logo-link" aria-label="ZEFIR"',
        1,
    )
    landing, replaced = re.subn(
        r'<pre class="logo">.*?</pre>',
        lambda _: f'<pre class="logo" style="font: bold clamp(8px, 2.4vw, 15px)/1.1 monospace">\n{escape(logo)}</pre>',
        landing,
        count=1,
        flags=re.DOTALL,
    )
    if not replaced:
        raise ValueError("Missing logo in Nano USB landing page template")
    landing_path.write_text(landing, encoding="utf-8")
    motd_path.write_text(f"{logo}\n\nZEFIR firmware #BUILD#\n", encoding="utf-8")


if __name__ == "__main__":
    main(*(Path(arg) for arg in sys.argv[1:]))
