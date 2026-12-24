"""Pruebas de ArenaStrings, merge 3 vías, XLSX nativo y descubrimiento multi-región."""

from __future__ import annotations

import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "src"))
sys.path.insert(0, str(ROOT / "scripts"))

from respaldar_datos_privados import merge_cambios_usuario_3way
from visor_roles_etl.core.arena import ArenaStrings
from visor_roles_etl.core.formats import rol_sort_key
from visor_roles_etl.core.xlsx import XlsxSheet, write_xlsx
from visor_roles_etl.pipelines.entorno import match_region_layer


class TestFormatsAndMerge(unittest.TestCase):
    def test_arena_deduplication(self) -> None:
        a = ArenaStrings()
        o1 = a.add("LINARES")
        o2 = a.add("LINARES")
        o3 = a.add("")
        self.assertEqual(o1, o2)
        self.assertEqual(o3, (0, 0))
        self.assertEqual(a.raw(), b"LINARES")

    def test_rol_sort_key_numeric(self) -> None:
        roles = ["7301-1000-1", "7301-200-1", "7301-20-5", "7301-20-12"]
        self.assertEqual(
            sorted(roles, key=rol_sort_key),
            ["7301-20-5", "7301-20-12", "7301-200-1", "7301-1000-1"],
        )

    def test_merge_3way_preserves_both_sides_and_renumbers_group_collision(self) -> None:
        base = "# Visor\nMETA\t7301-1-1\tBase\tRoles\t\t\n"
        local = base + "META\t7301-2-1\tLocal\tRoles\t\t\nGROUP\t10\tGL\tRoles\t\t\t7301-2-1\n"
        remote = base + "META\t7301-3-1\tRemote\tRoles\t\t\nGROUP\t10\tGR\tRoles\t\t\t7301-3-1\n"
        merged, warns = merge_cambios_usuario_3way(base, local, remote)
        self.assertIn("META\t7301-2-1\tLocal", merged)
        self.assertIn("META\t7301-3-1\tRemote", merged)
        self.assertIn("GROUP\t10\t", merged)
        self.assertIn("GROUP\t11\t", merged)
        self.assertTrue(any("colisión" in w for w in warns))

    def test_write_xlsx_produces_valid_ooxml(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out = Path(td) / "test.xlsx"
            write_xlsx(
                out,
                [
                    XlsxSheet(
                        name="Predios Filtrados",
                        headers=("ROL", "Comuna", "Superficie (ha)", "Avalúo"),
                        rows=[("7301-1-1", "LINARES", 12.5, 45_000_000)],
                        col_styles=(0, 0, 4, 3),
                        col_widths=(12, 16, 16, 18),
                    )
                ],
            )
            self.assertTrue(out.exists())
            with zipfile.ZipFile(out, "r") as zf:
                names = set(zf.namelist())
                self.assertIn("[Content_Types].xml", names)
                self.assertIn("xl/workbook.xml", names)
                self.assertIn("xl/styles.xml", names)
                self.assertIn("xl/worksheets/sheet1.xml", names)
                sheet_xml = zf.read("xl/worksheets/sheet1.xml").decode("utf-8")
                self.assertIn("45000000", sheet_xml)
                self.assertIn("LINARES", sheet_xml)

    def test_match_region_layer_national(self) -> None:
        self.assertTrue(match_region_layer("REGIÓN DE ÑUBLE // PRODUCTORES FRUTÍCOLAS", "XVI"))
        self.assertTrue(match_region_layer("IPT/PRC_RM_Norte", "RM"))
        self.assertTrue(match_region_layer("IPT/PRC_Los_Lagos", "X"))
        self.assertFalse(match_region_layer("IPT/PRC_Maule", "VIII"))


if __name__ == "__main__":
    unittest.main()

