"""Pruebas de catálogo nacional Chile (16 regiones) y proyecciones UTM."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))

from visor_roles_etl.core.chile import COMUNAS, REGIONS, find_comunas, region_for_sii_code
from visor_roles_etl.core.geo import lonlat_a_mercator, mercator_a_lonlat, srs_a_wgs84, utm_a_wgs84


class TestChileAndGeo(unittest.TestCase):
    def test_16_regions_and_all_comunas(self) -> None:
        self.assertEqual(len(REGIONS), 16)
        self.assertGreaterEqual(len(COMUNAS), 345)
        self.assertEqual(REGIONS[0].roman, "XV")
        self.assertEqual(REGIONS[-1].roman, "XII")

    def test_sii_codes_map_rm_and_new_regions(self) -> None:
        self.assertEqual(region_for_sii_code(13101, "SANTIAGO").roman, "RM")
        self.assertEqual(region_for_sii_code(15108, "").roman, "RM")
        self.assertEqual(region_for_sii_code(16106, "").roman, "RM")
        self.assertEqual(region_for_sii_code(8401, "CHILLAN").roman, "XVI")
        self.assertEqual(region_for_sii_code(1101, "ARICA").roman, "XV")
        self.assertEqual(region_for_sii_code(1201, "IQUIQUE").roman, "I")
        self.assertEqual(region_for_sii_code(10101, "VALDIVIA").roman, "XIV")
        self.assertEqual(region_for_sii_code(7301, "LINARES").roman, "VII")

    def test_find_comunas_flexible(self) -> None:
        hits = find_comunas(["Linares", "RM_SANTIAGO_CENTRO", "Puerto Montt"])
        self.assertEqual([h.sii_code for h in hits], ["VII_LINARES", "RM_SANTIAGO_CENTRO", "X_PUERTO_MONTT"])

    def test_utm_projections_19s_18s_12s(self) -> None:
        lon19, lat19 = utm_a_wgs84(266_000.0, 6_030_000.0, 19)
        self.assertAlmostEqual(lon19, -71.59, delta=0.05)
        self.assertAlmostEqual(lat19, -35.85, delta=0.05)

        lon18, lat18 = srs_a_wgs84(672_000.0, 5_407_000.0, 32718)
        self.assertAlmostEqual(lon18, -72.94, delta=0.05)
        self.assertAlmostEqual(lat18, -41.47, delta=0.05)

        lon12, lat12 = srs_a_wgs84(656_000.0, 6_996_000.0, 32712)
        self.assertAlmostEqual(lon12, -109.42, delta=0.05)
        self.assertAlmostEqual(lat12, -27.15, delta=0.05)

    def test_mercator_roundtrip(self) -> None:
        mx, my = lonlat_a_mercator(-71.59, -35.85)
        lon, lat = mercator_a_lonlat(mx, my)
        self.assertAlmostEqual(lon, -71.59, places=6)
        self.assertAlmostEqual(lat, -35.85, places=6)


if __name__ == "__main__":
    unittest.main()
