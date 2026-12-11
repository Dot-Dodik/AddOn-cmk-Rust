#!/usr/bin/env python3
"""
Checkmk GUI Menu Hook (~120 lines) for Checkmk Rust Add-on Suite:
-Checkmk's internal web UI requires a thin `.py` plugin file to register menu entries
 in `main_menu_registry` and `ViewRenderer`.
-All heavy lifting (NOC Command Center & Historical Excel/RRD `.xlsx` Exporter CGI)
 runs 100% as native compiled Rust binaries!
"""

import os
import sys
import tempfile
import urllib.parse
import datetime
import traceback


def _resolve_log_file() -> str:
    omd_root = os.environ.get("OMD_ROOT", "").strip()
    if omd_root:
        omd_log_dir = os.path.join(omd_root, "var", "log")
        if os.path.isdir(omd_log_dir):
            return os.path.join(omd_log_dir, "cmk_rust_addon.log")
    uid = getattr(os, "getuid", lambda: 0)()
    return os.path.join(tempfile.gettempdir(), f"cmk_rust_addon_{uid}.log")


LOG_FILE = _resolve_log_file()


def _log(msg: str) -> None:
    line = f"[{datetime.datetime.now().strftime('%Y-%m-%d %H:%M:%S')}] {msg}\n"
    try:
        with open(LOG_FILE, "a", encoding="utf-8") as f:
            f.write(line)
    except OSError as exc:
        sys.stderr.write(f"[cmk_rust_addon] Failed writing log {LOG_FILE}: {exc} | {line}")


def _resolve_noc_url(site: str) -> str:
    site_root = os.environ.get("OMD_ROOT", f"/omd/sites/{site}")
    conf_path = os.path.join(site_root, "etc", "cmk_noc_url.conf")
    try:
        if os.path.isfile(conf_path):
            with open(conf_path, "r", encoding="utf-8") as cf:
                val = cf.read().strip().rstrip("/")
                if val:
                    return val
    except OSError as exc:
        _log(f"Warning reading {conf_path}: {exc}")

    noc_port = os.environ.get("CMK_NOC_PORT", "3010").strip() or "3010"
    try:
        from cmk.gui.http import request

        fwd = (request.headers.get("X-Forwarded-Host") or "").split(",")[0].strip()
        raw_host = fwd or (request.headers.get("Host") or "").strip()
        if raw_host:
            parsed = urllib.parse.urlsplit(f"//{raw_host}")
            hostname = parsed.hostname or raw_host.split(":")[0]
            if ":" in hostname and not hostname.startswith("["):
                hostname = f"[{hostname}]"
            return f"http://{hostname}:{noc_port}"
    except Exception as exc:
        _log(f"Dynamic host fallback: {exc}")

    return f"http://localhost:{noc_port}"


try:
    import cmk.gui.view_renderer as _vr
    try:
        from cmk.gui.page_menu_entry import PageMenuEntry, make_external_link
    except ImportError:
        from cmk.gui.page_menu import PageMenuEntry  # type: ignore[no-redef]
        try:
            from cmk.gui.page_menu import make_external_link  # type: ignore[no-redef]
        except ImportError:
            from cmk.gui.page_menu_entry import make_external_link  # type: ignore[no-redef]
    from cmk.gui.type_defs import StaticIcon, IconNames
    from cmk.gui.http import request
    from cmk.gui.i18n import _

    if hasattr(_vr, "ViewRenderer") and not getattr(_vr.ViewRenderer, "_cmk_rust_excel_patched", False):
        _orig_export = _vr.ViewRenderer._page_menu_entries_export_data

        def _rust_export_entry(self, *args, **kwargs):
            yield from _orig_export(self, *args, **kwargs)
            try:
                site = os.environ.get("OMD_SITE", "cmk")
                host = (request.var("host") or request.var("host_name") or "").strip()
                url = f"/{site}/cmk_excel?host={urllib.parse.quote(host)}" if host else f"/{site}/cmk_excel"
                title = (_("Export Excel (.xlsx) — %s") % host) if host else _("Export Excel (.xlsx) & Histori")
                icon_obj = getattr(IconNames, "download_csv", getattr(IconNames, "icons", None))
                yield PageMenuEntry(
                    title=title,
                    icon_name=StaticIcon(icon_obj) if icon_obj else "download",
                    item=make_external_link(url),
                )
            except Exception as exc:
                _log(f"Export menu error: {exc}")

        _vr.ViewRenderer._page_menu_entries_export_data = _rust_export_entry
        _vr.ViewRenderer._cmk_rust_excel_patched = True
except Exception:
    _log(f"ViewRenderer hook error: {traceback.format_exc()}")


try:
    from cmk.gui.main_menu import main_menu_registry
    from cmk.gui.main_menu_types import MainMenu, MainMenuTopic, MainMenuItem
    try:
        from cmk.gui.main_menu_types import RenderTopics
    except ImportError:
        RenderTopics = None
    from cmk.gui.type_defs import StaticIcon, IconNames
    from cmk.gui.i18n import _

    _site = os.environ.get("OMD_SITE", "cmk")

    def _pick_icon(names):
        for n in names:
            if hasattr(IconNames, n):
                return StaticIcon(getattr(IconNames, n))
        return StaticIcon(list(IconNames)[0])

    def _has_valid_sidebar_svg(site: str, icon_name: str) -> bool:
        """Checkmk's left sidebar renders SVG icons (`icon_<name>.svg`, and `_active.svg` if used).
        Icons that only exist as `.png` (like `download_csv`) break when clicked in the sidebar."""
        site_root = os.environ.get("OMD_ROOT", f"/omd/sites/{site}")
        search_dirs = [
            os.path.join(site_root, "local/share/check_mk/web/htdocs/themes/modern-dark/images"),
            os.path.join(site_root, "share/check_mk/web/htdocs/themes/modern-dark/images"),
            os.path.join(site_root, "share/check_mk/web/htdocs/themes/facelift/images"),
        ]
        needs_active = any(
            os.path.isfile(os.path.join(d, "icon_main_monitoring_active.svg"))
            for d in search_dirs
        )
        for d in search_dirs:
            base_svg = os.path.isfile(os.path.join(d, f"icon_{icon_name}.svg"))
            active_svg = os.path.isfile(os.path.join(d, f"icon_{icon_name}_active.svg"))
            if base_svg and (active_svg or not needs_active):
                return True
        return False

    def _pick_sidebar_main_icon(site: str, candidates):
        for n in candidates:
            if hasattr(IconNames, n) and _has_valid_sidebar_svg(site, n):
                return StaticIcon(getattr(IconNames, n))
        for fallback in ("main_customize", "main_monitoring", "main_help"):
            if hasattr(IconNames, fallback):
                return StaticIcon(getattr(IconNames, fallback))
        return StaticIcon(list(IconNames)[0])

    # Sidebar icon MUST have `_active.svg` so it never breaks when clicked;
    # Popup topic/item icons can safely use `download_csv`.
    icon_excel_sidebar = _pick_sidebar_main_icon(
        _site,
        ["main_reporting", "main_pagetypes", "main_customize", "main_monitoring"],
    )
    icon_excel_item = _pick_icon(["download_csv", "download", "export", "icons"])
    icon_noc_sidebar = _pick_sidebar_main_icon(
        _site,
        ["main_dashboards", "main_monitoring"],
    )
    icon_noc_item = _pick_icon(["main_dashboards", "dashboards", "main_monitoring", "icons"])

    def _build_main_menu(name, title, icon, sort_index, topics_fn, info_line_fn, onopen):
        fields = getattr(MainMenu, "_fields", ())
        if RenderTopics is not None and ("action" in fields or not fields):
            return MainMenu(
                name=name,
                title=title,
                icon=icon,
                sort_index=sort_index,
                action=RenderTopics(
                    topics=topics_fn,
                    info_line=info_line_fn,
                ),
                onopen=onopen,
            )
        return MainMenu(
            name=name,
            title=title,
            icon=icon,
            sort_index=sort_index,
            topics=topics_fn,
            info_line=info_line_fn,
            onopen=onopen,
        )

    main_menu_registry.register(
        _build_main_menu(
            name="cmk_excel_exporter",
            title=_("Excel Exporter"),
            icon=icon_excel_sidebar,
            sort_index=18,
            topics_fn=lambda _perms: [
                MainMenuTopic(
                    name="excel_tools",
                    title=_("Checkmk Excel & SLA Exporter (Rust)"),
                    icon=icon_excel_item,
                    entries=[
                        MainMenuItem(
                            name="open_excel_portal",
                            title=_("Buka Portal Excel & SLA Exporter (.xlsx)"),
                            url=f"/{_site}/cmk_excel",
                            target="main",
                            sort_index=10,
                            icon=icon_excel_item,
                        ),
                        MainMenuItem(
                            name="open_excel_new_tab",
                            title=_("Buka Portal Exporter di Tab Baru"),
                            url=f"/{_site}/cmk_excel",
                            target="_blank",
                            sort_index=20,
                            icon=icon_excel_item,
                        ),
                    ],
                )
            ],
            info_line_fn=lambda: "Rust Static OOXML & RRD Exporter",
            onopen='cmk.popup_menu.main_menu_reset_default_expansion("cmk_excel_exporter");',
        )
    )

    main_menu_registry.register(
        _build_main_menu(
            name="cmk_noc_center",
            title=_("NOC Command Center"),
            icon=icon_noc_sidebar,
            sort_index=19,
            topics_fn=lambda _perms: [
                MainMenuTopic(
                    name="noc_tools",
                    title=_("Real-Time NOC Operations (Rust)"),
                    icon=icon_noc_item,
                    entries=[
                        MainMenuItem(
                            name="open_noc_dashboard",
                            title=_("Buka NOC Command Center Dashboard"),
                            url=_resolve_noc_url(_site),
                            target="main",
                            sort_index=10,
                            icon=icon_noc_item,
                        ),
                        MainMenuItem(
                            name="open_noc_new_tab",
                            title=_("Buka NOC Dashboard di Tab Baru"),
                            url=_resolve_noc_url(_site),
                            target="_blank",
                            sort_index=20,
                            icon=icon_noc_item,
                        ),
                    ],
                )
            ],
            info_line_fn=lambda: "Rust Axum Telemetry & Incident Engine",
            onopen='cmk.popup_menu.main_menu_reset_default_expansion("cmk_noc_center");',
        )
    )
except Exception:
    _log(f"MainMenu hook error: {traceback.format_exc()}")
