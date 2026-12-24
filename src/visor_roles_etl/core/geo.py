"""Proyecciones y geometría planar compartida para todo Chile (19S, 18S, 17S, 12S, WGS84, Mercator)."""

from __future__ import annotations

import math

MERCATOR_R = 6_378_137.0

_WGS84_A = 6_378_137.0
_WGS84_F = 1.0 / 298.257223563
_WGS84_E2 = 2.0 * _WGS84_F - _WGS84_F * _WGS84_F
_WGS84_E4 = _WGS84_E2 * _WGS84_E2
_WGS84_E6 = _WGS84_E4 * _WGS84_E2
_WGS84_EP2 = _WGS84_E2 / (1.0 - _WGS84_E2)
_UTM_K0 = 0.9996
_UTM_E0 = 500_000.0
_UTM_N0_SUR = 10_000_000.0
_E1 = (1.0 - math.sqrt(1.0 - _WGS84_E2)) / (1.0 + math.sqrt(1.0 - _WGS84_E2))
_M_FACTOR = _WGS84_A * (1.0 - _WGS84_E2 / 4.0 - 3.0 * _WGS84_E4 / 64.0 - 5.0 * _WGS84_E6 / 256.0)
_MU_C1 = 3.0 * _E1 / 2.0 - 27.0 * (_E1**3) / 32.0
_MU_C2 = 21.0 * (_E1**2) / 16.0 - 55.0 * (_E1**4) / 32.0
_MU_C3 = 151.0 * (_E1**3) / 96.0
_MU_C4 = 1097.0 * (_E1**4) / 512.0


def utm_a_wgs84(este: float, norte: float, huso: int, sur: bool = True) -> tuple[float, float]:
    """Convierte coordenadas UTM (cualquier huso, WGS84) a (lon, lat) en grados."""
    lon0 = math.radians(huso * 6 - 183)
    x = este - _UTM_E0
    y = norte - (_UTM_N0_SUR if sur else 0.0)
    mu = (y / _UTM_K0) / _M_FACTOR

    phi1 = (
        mu
        + _MU_C1 * math.sin(2.0 * mu)
        + _MU_C2 * math.sin(4.0 * mu)
        + _MU_C3 * math.sin(6.0 * mu)
        + _MU_C4 * math.sin(8.0 * mu)
    )
    sp = math.sin(phi1)
    cp = math.cos(phi1)
    tp = math.tan(phi1)
    denom = 1.0 - _WGS84_E2 * sp * sp
    n1 = _WGS84_A / math.sqrt(denom)
    r1 = _WGS84_A * (1.0 - _WGS84_E2) / (denom * math.sqrt(denom))
    t1 = tp * tp
    c1 = _WGS84_EP2 * cp * cp
    d = x / (n1 * _UTM_K0)
    d2 = d * d
    d3 = d2 * d
    d4 = d2 * d2
    d5 = d4 * d
    d6 = d4 * d2

    lat = phi1 - (n1 * tp / r1) * (
        d2 / 2.0
        - (5.0 + 3.0 * t1 + 10.0 * c1 - 4.0 * c1 * c1 - 9.0 * _WGS84_EP2) * d4 / 24.0
        + (61.0 + 90.0 * t1 + 298.0 * c1 + 45.0 * t1 * t1 - 252.0 * _WGS84_EP2 - 3.0 * c1 * c1)
        * d6
        / 720.0
    )
    lon = lon0 + (
        d
        - (1.0 + 2.0 * t1 + c1) * d3 / 6.0
        + (5.0 - 2.0 * c1 + 28.0 * t1 - 3.0 * c1 * c1 + 8.0 * _WGS84_EP2 + 24.0 * t1 * t1)
        * d5
        / 120.0
    ) / cp
    return math.degrees(lon), math.degrees(lat)


def utm19s_a_wgs84(este: float, norte: float) -> tuple[float, float]:
    """Compatibilidad: UTM zona 19S (EPSG:32719) -> (lon, lat)."""
    return utm_a_wgs84(este, norte, huso=19, sur=True)


def srs_a_wgs84(x: float, y: float, srs_id: int) -> tuple[float, float]:
    """Convierte desde cualquier SRS chileno soportado a (lon, lat) WGS84."""
    if srs_id == 4326:
        return x, y
    if srs_id == 3857:
        return mercator_a_lonlat(x, y)
    if srs_id in (32719, 24879):
        return utm_a_wgs84(x, y, 19, True)
    if srs_id in (32718, 24878):
        return utm_a_wgs84(x, y, 18, True)
    if srs_id == 32717:
        return utm_a_wgs84(x, y, 17, True)
    if srs_id == 32712:
        return utm_a_wgs84(x, y, 12, True)
    raise ValueError(f"CRS no soportado: EPSG:{srs_id}")


def lonlat_a_mercator(lon_deg: float, lat_deg: float) -> tuple[float, float]:
    lat_c = max(min(lat_deg, 85.05112878), -85.05112878)
    mx = MERCATOR_R * math.radians(lon_deg)
    my = MERCATOR_R * math.log(math.tan(math.pi * 0.25 + math.radians(lat_c) * 0.5))
    return mx, my


def mercator_a_lonlat(mx: float, my: float) -> tuple[float, float]:
    lon = math.degrees(mx / MERCATOR_R)
    lat = math.degrees(2.0 * math.atan(math.exp(my / MERCATOR_R)) - math.pi * 0.5)
    return lon, lat


def area_anillo_m2(coords: list[tuple[float, float]]) -> float:
    n = len(coords)
    if n < 3:
        return 0.0
    suma = 0.0
    for i in range(n):
        x1, y1 = coords[i]
        x2, y2 = coords[(i + 1) % n]
        suma += x1 * y2 - x2 * y1
    return abs(suma) * 0.5


def point_in_ring(px: float, py: float, ring: list[tuple[float, float]]) -> bool:
    n = len(ring)
    if n < 3:
        return False
    inside = False
    j = n - 1
    for i in range(n):
        xi, yi = ring[i]
        xj, yj = ring[j]
        if ((yi > py) != (yj > py)) and (px < (xj - xi) * (py - yi) / (yj - yi) + xi):
            inside = not inside
        j = i
    return inside


def point_in_rings(px: float, py: float, rings: list[list[tuple[float, float]]]) -> bool:
    """Paridad even-odd (soporta anillos exteriores + huecos)."""
    if not rings:
        return False
    inside = False
    for r in rings:
        if point_in_ring(px, py, r):
            inside = not inside
    return inside


def dist_point_to_segment_sq(
    px: float, py: float, ax: float, ay: float, bx: float, by: float
) -> float:
    dx = bx - ax
    dy = by - ay
    l2 = dx * dx + dy * dy
    if l2 <= 1e-12:
        return (px - ax) ** 2 + (py - ay) ** 2
    t = max(0.0, min(1.0, ((px - ax) * dx + (py - ay) * dy) / l2))
    cx = ax + t * dx
    cy = ay + t * dy
    return (px - cx) ** 2 + (py - cy) ** 2


def dist_point_to_rings(px: float, py: float, rings: list[list[tuple[float, float]]]) -> float:
    best_sq = float("inf")
    for r in rings:
        n = len(r)
        for i in range(n):
            ax, ay = r[i]
            bx, by = r[(i + 1) % n]
            d2 = dist_point_to_segment_sq(px, py, ax, ay, bx, by)
            if d2 < best_sq:
                best_sq = d2
    return math.sqrt(best_sq)

