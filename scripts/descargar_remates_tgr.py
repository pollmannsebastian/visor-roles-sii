#!/usr/bin/env python3
"""
Descargador rápido de Remates TGR (`https://remates.tgr.cl/remates/inicio`) vía Playwright.

Reutiliza las comunas activas de `visor_roles/data/roles.bin` (o `--comunas`),
maneja Angular Material (`mat-select`, autocompletado SIN tildes, `cdk-overlay-container`,
acordeones `mat-expansion-panel` y paginador a 100 ítems) SIN entrar a `Detalle >`.

Optimizaciones:
  - Una sola carga de la SPA (no recarga Angular en cada comuna, salvo fallback ante error).
  - Bloquea `image`, `media` y `font` para ahorrar RAM/ancho de banda y acelerar la carga.
  - Extrae cada tabla completa en 1 única llamada JS (`evaluate`) en vez de N×M roundtrips.
  - Usa Chrome instalado (`channel="chrome"`) con respaldo automático a Chromium de Playwright.
  - Sin dependencias pesadas (no requiere `polars` ni `openpyxl`; solo `playwright` + stdlib).

Uso:
  python scripts/descargar_remates_tgr.py
  python scripts/descargar_remates_tgr.py --actualizar-bin
  python scripts/descargar_remates_tgr.py --comunas LINARES LONGAVI --visible
"""

from __future__ import annotations

import argparse
import csv
import re
import sys
import time
from dataclasses import dataclass
from pathlib import Path

from playwright.sync_api import Locator, Page, TimeoutError as PWTimeoutError, sync_playwright

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from descargar_entorno_v2 import (  # noqa: E402
    DEFAULT_CACHE_DIR,
    DEFAULT_OUTPUT_BIN,
    DEFAULT_ROLES_BIN,
    build_entorno_bin,
    load_roles_bin,
    norm_txt,
)

URL_TGR = "https://remates.tgr.cl/remates/inicio"
DEFAULT_OUT_CSV = DEFAULT_CACHE_DIR / "remates_tgr.csv"

# Extracción en 1 solo viaje Python <-> Chromium por página de tabla
_JS_EXTRACT_TABLE = """
(tbl) => {
  const headers = Array.from(
    tbl.querySelectorAll('thead th, tr[mat-header-row] th, mat-header-cell')
  ).map(el => (el.innerText || '').trim().toUpperCase());

  const idx = { nombre_deudor: -1, rol_avaluo: -1, ubicacion: -1, exp_administrativo: -1, tasacion: -1 };
  headers.forEach((h, i) => {
    if (idx.nombre_deudor < 0 && h.includes('DEUDOR')) idx.nombre_deudor = i;
    else if (idx.rol_avaluo < 0 && h.includes('ROL')) idx.rol_avaluo = i;
    else if (idx.ubicacion < 0 && (h.includes('UBICAC') || h.includes('DIRECC'))) idx.ubicacion = i;
    else if (idx.exp_administrativo < 0 && h.includes('EXP')) idx.exp_administrativo = i;
    else if (idx.tasacion < 0 && h.includes('TASAC')) idx.tasacion = i;
  });

  const rows = Array.from(tbl.querySelectorAll('tbody tr, mat-row'));
  const out = [];
  for (const r of rows) {
    const cells = Array.from(r.querySelectorAll('td, mat-cell'));
    if (cells.length === 0) continue;
    const get = (k) => {
      if (idx[k] < 0 || idx[k] >= cells.length) return '';
      const target = cells[idx[k]].querySelector('.element-table') || cells[idx[k]];
      return (target.innerText || '').replace(/\\s+/g, ' ').trim();
    };
    const nombre_deudor = get('nombre_deudor');
    const rol_avaluo = get('rol_avaluo');
    if (!nombre_deudor && !rol_avaluo) continue;
    out.push({
      nombre_deudor,
      rol_avaluo,
      ubicacion: get('ubicacion'),
      exp_administrativo: get('exp_administrativo'),
      tasacion: get('tasacion'),
    });
  }
  return out;
}
"""

_JS_WAIT_RESULTS = """
() => {
  const panels = document.querySelectorAll('mat-expansion-panel').length;
  if (panels > 0) return 'panels';
  const txt = (document.body.innerText || '').toLowerCase();
  if (
    txt.includes('no se encontraron') ||
    txt.includes('sin resultados') ||
    txt.includes('no existen remates') ||
    txt.includes('no hay remates') ||
    txt.includes('0 resultados')
  ) return 'empty';
  return false;
}
"""

_JS_DETECT_CAPTCHA = """
() => {
  const txt = (document.body.innerText || '').toLowerCase();
  return (
    Boolean(document.querySelector('iframe[src*="recaptcha"], iframe[src*="hcaptcha"], iframe[src*="turnstile"]')) ||
    txt.includes('verifica que eres humano') ||
    txt.includes('verify you are human')
  );
}
"""


@dataclass
class RemateRow:
    comuna: str
    nombre_deudor: str
    ubicacion: str
    expediente: str
    rol_avaluo: str
    tasacion: int
    fecha_remate: str
    tribunal: str
    url_pdf: str = ""


def parse_tasacion(raw: str) -> int:
    # Tomar solo el primer monto (evita concatenar spans de accesibilidad tipo "$350.607.748 350607748 pesos")
    m = re.search(r"[\d.]+", raw or "")
    if not m:
        return 0
    digs = re.sub(r"[^\d]", "", m.group(0))
    return int(digs) if digs else 0


def parse_header_meta(header_text: str) -> tuple[str, str]:
    clean = " ".join((header_text or "").split())
    fecha = ""
    m_d = re.search(r"\b(\d{2}[/-]\d{2}[/-]\d{4}|\d{4}-\d{2}-\d{2})\b", clean)
    if m_d:
        fecha = m_d.group(1)
    return clean, fecha


def launch_browser(pw, headless: bool):
    """Usa Google Chrome del sistema si está disponible; si no, Chromium de Playwright."""
    try:
        return pw.chromium.launch(channel="chrome", headless=headless)
    except Exception:
        return pw.chromium.launch(headless=headless)


def setup_fast_routing(page: Page) -> None:
    """Bloquea imágenes, audio/video y fuentes para acelerar carga y bajar RAM."""
    blocked = {"image", "media", "font"}

    def _handle(route):
        if route.request.resource_type in blocked:
            route.abort()
        else:
            route.continue_()

    page.route("**/*", _handle)


def ensure_search_mode_comuna(page: Page) -> None:
    tipo_select = page.locator("mat-select").first
    tipo_select.wait_for(state="visible", timeout=20_000)
    cur_txt = (tipo_select.inner_text() or "").strip().upper()
    if cur_txt == "COMUNA":
        return
    tipo_select.click()
    opt = page.locator(
        "div.cdk-overlay-container mat-option",
        has_text=re.compile(r"^\s*Comuna\s*$", re.I),
    ).first
    opt.wait_for(state="visible", timeout=10_000)
    opt.click()
    page.locator("input[role='combobox'], input[matinput]").first.wait_for(
        state="visible", timeout=10_000
    )


def submit_comuna_search(page: Page, comuna_norm: str) -> None:
    ensure_search_mode_comuna(page)

    inp = page.locator("input[role='combobox'], input[matinput]").first
    inp.wait_for(state="visible", timeout=10_000)

    # Esperar explícitamente la aparición de la opción en cdk-overlay-container
    # (con 1 reintento por si el catálogo de comunas aún estaba cargando)
    word_pat = re.compile(rf"\b{re.escape(comuna_norm)}\b", re.I)
    exact_pat = re.compile(rf"^\s*{re.escape(comuna_norm)}\s*$", re.I)
    for attempt in range(2):
        inp.click()
        inp.fill("")
        inp.type(comuna_norm, delay=40)
        word = page.locator("div.cdk-overlay-container mat-option", has_text=word_pat).first
        try:
            word.wait_for(state="visible", timeout=8_000)
            exact = page.locator("div.cdk-overlay-container mat-option", has_text=exact_pat)
            if exact.count() > 0:
                exact.first.click()
            else:
                word.click()
            break
        except PWTimeoutError:
            if attempt == 1:
                raise
            page.wait_for_timeout(800)

    btn = page.get_by_role("button", name=re.compile(r"Buscar", re.I))
    btn.wait_for(state="visible", timeout=10_000)
    page.wait_for_function("b => !b.disabled", arg=btn.element_handle(), timeout=5_000)
    # Esperar la respuesta real de Angular para evitar leer paneles viejos de la comuna anterior
    try:
        with page.expect_response(
            lambda r: "getListaRematesActivos" in r.url and r.status < 500,
            timeout=12_000,
        ):
            btn.click()
        page.wait_for_timeout(450)
    except PWTimeoutError:
        btn.click()
        try:
            page.wait_for_function(_JS_WAIT_RESULTS, timeout=5_000)
            page.wait_for_timeout(400)
        except PWTimeoutError:
            page.wait_for_timeout(300)


def maximize_page_size(panel: Locator, objetivo: int = 100) -> None:
    page = panel.page
    sel = panel.locator(
        "mat-paginator mat-select, "
        ".mat-mdc-paginator-page-size-select mat-select, "
        ".mat-paginator-page-size-select mat-select"
    ).first
    if sel.count() == 0 or not sel.is_visible():
        return
    cur_digits = re.sub(r"[^\d]", "", sel.inner_text() or "")
    if cur_digits and int(cur_digits) >= objetivo:
        return

    sel.scroll_into_view_if_needed(timeout=3_000)
    sel.click(timeout=5_000)
    opts = page.locator("div.cdk-overlay-container mat-option")
    try:
        opts.first.wait_for(state="visible", timeout=4_000)
    except PWTimeoutError:
        page.keyboard.press("Escape")
        return

    nums: list[tuple[int, Locator]] = []
    for i in range(opts.count()):
        op = opts.nth(i)
        d = re.sub(r"[^\d]", "", op.inner_text() or "")
        if d:
            nums.append((int(d), op))

    if not nums:
        page.keyboard.press("Escape")
        return

    exact = [op for val, op in nums if val == objetivo]
    if exact:
        exact[0].click(timeout=5_000)
    else:
        max(nums, key=lambda x: x[0])[1].click(timeout=5_000)

    try:
        opts.first.wait_for(state="hidden", timeout=4_000)
    except PWTimeoutError:
        pass
    page.wait_for_timeout(450)


def extract_panel_rows(
    panel: Locator,
    comuna_norm: str,
    tribunal: str,
    fecha: str,
    items_por_pagina: int,
) -> list[RemateRow]:
    tabla = panel.locator("table, mat-table").first
    if tabla.count() == 0 or not tabla.is_visible():
        return []

    maximize_page_size(panel, objetivo=items_por_pagina)

    out: list[RemateRow] = []
    seen_pages: set[tuple[str, ...]] = set()

    while True:
        raw_rows = tabla.evaluate(_JS_EXTRACT_TABLE)
        sig = tuple((r["rol_avaluo"], r["exp_administrativo"], r["nombre_deudor"]) for r in raw_rows)
        if sig and sig in seen_pages:
            break
        seen_pages.add(sig)

        for r in raw_rows:
            out.append(
                RemateRow(
                    comuna=comuna_norm,
                    nombre_deudor=r["nombre_deudor"],
                    ubicacion=r["ubicacion"],
                    expediente=r["exp_administrativo"],
                    rol_avaluo=r["rol_avaluo"],
                    tasacion=parse_tasacion(r["tasacion"]),
                    fecha_remate=fecha,
                    tribunal=tribunal,
                )
            )

        btn_next = panel.locator(
            "button.mat-mdc-paginator-navigation-next, "
            "button.mat-paginator-navigation-next"
        ).first
        if btn_next.count() == 0 or not btn_next.is_visible():
            break
        if (
            btn_next.get_attribute("disabled") is not None
            or btn_next.get_attribute("aria-disabled") == "true"
        ):
            break

        prev_first = raw_rows[0]["rol_avaluo"] if raw_rows else ""
        btn_next.scroll_into_view_if_needed(timeout=3_000)
        btn_next.click(timeout=5_000)
        try:
            page_wait = panel.page
            page_wait.wait_for_function(
                """([tbl, prev]) => {
                    const c = tbl.querySelector('tbody tr td, mat-row mat-cell');
                    return !c || (tbl.innerText || '').indexOf(prev) === -1;
                }""",
                arg=[tabla.element_handle(), prev_first],
                timeout=3_000,
            )
        except PWTimeoutError:
            panel.page.wait_for_timeout(450)

    return out


def scrape_comuna(page: Page, comuna: str, items_por_pagina: int, need_goto: bool) -> tuple[list[RemateRow], int]:
    comuna_norm = norm_txt(comuna)
    if need_goto:
        page.goto(URL_TGR, wait_until="networkidle", timeout=35_000)
        page.locator("mat-select").first.wait_for(state="visible", timeout=20_000)

    if page.evaluate(_JS_DETECT_CAPTCHA):
        raise RuntimeError("CAPTCHA / verificación detectada en remates.tgr.cl — proceso detenido.")

    submit_comuna_search(page, comuna_norm)

    paneles = page.locator("mat-expansion-panel")
    n_pan = paneles.count()
    if n_pan == 0:
        return [], 0

    rows: list[RemateRow] = []
    for idx in range(n_pan):
        panel = paneles.nth(idx)
        header = panel.locator("mat-expansion-panel-header").first
        header.scroll_into_view_if_needed(timeout=4_000)
        tribunal, fecha = parse_header_meta(header.inner_text())

        if header.get_attribute("aria-expanded") != "true":
            header.click(timeout=5_000)
            try:
                page.wait_for_function(
                    "el => el.getAttribute('aria-expanded') === 'true'",
                    arg=header.element_handle(),
                    timeout=3_000,
                )
            except PWTimeoutError:
                pass
            page.wait_for_timeout(550)

        try:
            panel.locator("table, mat-table").first.wait_for(state="visible", timeout=3_500)
        except PWTimeoutError:
            continue

        rows.extend(
            extract_panel_rows(
                panel,
                comuna_norm=comuna_norm,
                tribunal=tribunal,
                fecha=fecha,
                items_por_pagina=items_por_pagina,
            )
        )
    return rows, n_pan


def scrape_all_comunas(
    comunas: list[str],
    items_por_pagina: int = 100,
    headless: bool = True,
) -> tuple[list[RemateRow], dict[str, int]]:
    dedup: dict[tuple[str, str, str], RemateRow] = {}
    counts: dict[str, int] = {}

    need_goto = True
    failed_comunas = 0
    with sync_playwright() as pw:
        browser = launch_browser(pw, headless=headless)
        context = browser.new_context(viewport={"width": 1366, "height": 900})
        page = context.new_page()
        setup_fast_routing(page)

        for comuna in comunas:
            cn = norm_txt(comuna)
            t0 = time.perf_counter()
            n_pan = 0
            try:
                found, n_pan = scrape_comuna(page, cn, items_por_pagina=items_por_pagina, need_goto=need_goto)
                need_goto = False
            except RuntimeError:
                browser.close()
                raise
            except Exception as exc:
                print(f"  [reintento con recarga] {cn}: {exc}", flush=True)
                need_goto = True
                try:
                    found, n_pan = scrape_comuna(page, cn, items_por_pagina=items_por_pagina, need_goto=True)
                    need_goto = False
                except Exception as exc2:
                    print(f"  [error] {cn}: {exc2}", flush=True)
                    failed_comunas += 1
                    found = []
                    if "ERR_NAME_NOT_RESOLVED" in str(exc2) or "ERR_INTERNET_DISCONNECTED" in str(exc2):
                        browser.close()
                        raise RuntimeError(f"Sin conexión a remates.tgr.cl: {exc2}") from exc2

            kept = 0
            for r in found:
                # Filtrar filas residuales si el sitio dejó otro resultado de otra comuna
                rol_up = norm_txt(r.rol_avaluo)
                if "-" in rol_up:
                    prefix = rol_up.split("-", 1)[0].strip()
                    if prefix and not prefix.isdigit() and prefix != cn:
                        continue
                key = (r.comuna, r.rol_avaluo.strip().upper(), r.expediente.strip().upper())
                if key not in dedup:
                    dedup[key] = r
                    kept += 1
            counts[cn] = kept
            dt = time.perf_counter() - t0
            print(f"  {cn:<16} -> {kept:3d} remate(s) en {n_pan} panel(es) ({dt:.1f} s)", flush=True)

        browser.close()

    if failed_comunas == len(comunas) and comunas:
        raise RuntimeError("Fallaron todas las comunas; no se sobrescribió el CSV existente.")

    return list(dedup.values()), counts


def write_csv(rows: list[RemateRow], out_csv: Path) -> None:
    out_csv.parent.mkdir(parents=True, exist_ok=True)
    fieldnames = [
        "comuna",
        "nombre_deudor",
        "ubicacion",
        "expediente",
        "rol_avaluo",
        "tasacion",
        "fecha_remate",
        "tribunal",
        "url_pdf",
    ]
    with open(out_csv, "w", encoding="utf-8-sig", newline="") as fh:
        w = csv.DictWriter(fh, fieldnames=fieldnames)
        w.writeheader()
        for r in rows:
            w.writerow(
                {
                    "comuna": r.comuna,
                    "nombre_deudor": r.nombre_deudor,
                    "ubicacion": r.ubicacion,
                    "expediente": r.expediente,
                    "rol_avaluo": r.rol_avaluo,
                    "tasacion": r.tasacion,
                    "fecha_remate": r.fecha_remate,
                    "tribunal": r.tribunal,
                    "url_pdf": r.url_pdf,
                }
            )


def main() -> int:
    ap = argparse.ArgumentParser(
        description="Extrae remates activos TGR para tus comunas (sin entrar a Detalle) y guarda data/entorno/remates_tgr.csv."
    )
    ap.add_argument("--roles-bin", type=Path, default=DEFAULT_ROLES_BIN)
    ap.add_argument("--comunas", nargs="+", help="Lista manual de comunas (por defecto lee roles.bin).")
    ap.add_argument("--output", type=Path, default=DEFAULT_OUT_CSV)
    ap.add_argument("--items-por-pagina", type=int, default=100)
    ap.add_argument("--visible", action="store_true", help="Muestra la ventana de Chrome.")
    ap.add_argument(
        "--actualizar-bin",
        action="store_true",
        help="Regenera inmediatamente visor_roles/data/entorno_v2.bin usando caché local.",
    )
    ap.add_argument("--ttl-horas", type=float, default=24.0, help="Omite scraping si el CSV es más reciente que este TTL (0 = siempre).")
    ap.add_argument("--forzar", action="store_true", help="Ignora el TTL y vuelve a consultar remates.tgr.cl.")
    args = ap.parse_args()

    if not args.forzar and args.ttl_horas > 0 and args.output.exists() and args.output.stat().st_size > 0:
        age_h = (time.time() - args.output.stat().st_mtime) / 3600.0
        if age_h < args.ttl_horas:
            print(f"remates_tgr.csv al día ({age_h:.1f} h < TTL {args.ttl_horas:.0f} h). Usa --forzar para actualizar.")
            if args.actualizar_bin and args.roles_bin.exists():
                build_entorno_bin(args.roles_bin, DEFAULT_CACHE_DIR, DEFAULT_OUTPUT_BIN, refresh=False)
            return 0

    if args.comunas:
        comunas = [norm_txt(c) for c in args.comunas]
    elif args.roles_bin.exists():
        _, _, coms, _ = load_roles_bin(args.roles_bin)
        comunas = [n for n, _ in coms]
    else:
        print(f"ERROR: No se encontró {args.roles_bin} y no se indicó --comunas.")
        return 1

    t0 = time.perf_counter()
    print(f"Consultando remates TGR en {len(comunas)} comuna(s) (sin abrir Detalle)...")
    rows, _counts = scrape_all_comunas(
        comunas=comunas,
        items_por_pagina=args.items_por_pagina,
        headless=not args.visible,
    )
    write_csv(rows, args.output)
    print(
        f"\nListo: {len(rows)} remate(s) únicos -> {args.output} ({time.perf_counter() - t0:.1f} s)"
    )

    if args.actualizar_bin and args.roles_bin.exists():
        build_entorno_bin(args.roles_bin, DEFAULT_CACHE_DIR, DEFAULT_OUTPUT_BIN, refresh=False)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
