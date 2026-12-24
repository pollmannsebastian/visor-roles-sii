"""Catálogo oficial de las 16 regiones y comunas de Chile (orden Norte -> Sur) según SII."""

from __future__ import annotations

import re
import unicodedata
from dataclasses import dataclass


@dataclass(frozen=True, slots=True)
class RegionMeta:
    roman: str
    name: str
    order: int
    # Nombres en servicios ArcGIS regionales
    arcgis_tokens: tuple[str, ...]


@dataclass(frozen=True, slots=True)
class ComunaMeta:
    region: str
    name: str
    slug: str
    norm: str

    @property
    def sii_code(self) -> str:
        return f"{self.region}_{self.slug}"


REGIONS: tuple[RegionMeta, ...] = (
    RegionMeta('XV', 'Arica y Parinacota', 0, ('ARICA', 'PARINACOTA')),
    RegionMeta('I', 'Tarapacá', 1, ('TARAPACA',)),
    RegionMeta('II', 'Antofagasta', 2, ('ANTOFAGASTA',)),
    RegionMeta('III', 'Atacama', 3, ('ATACAMA',)),
    RegionMeta('IV', 'Coquimbo', 4, ('COQUIMBO',)),
    RegionMeta('V', 'Valparaíso', 5, ('VALPARAISO',)),
    RegionMeta('RM', 'Metropolitana', 6, ('METROPOLITANA', 'RM_NORTE', 'RM_SUR')),
    RegionMeta('VI', "O'Higgins", 7, ('HIGGINS', 'OHIGGINS')),
    RegionMeta('VII', 'Maule', 8, ('MAULE',)),
    RegionMeta('XVI', 'Ñuble', 9, ('NUBLE',)),
    RegionMeta('VIII', 'Biobío', 10, ('BIOBIO',)),
    RegionMeta('IX', 'La Araucanía', 11, ('ARAUCANIA',)),
    RegionMeta('XIV', 'Los Ríos', 12, ('LOS RIOS', 'LOS_RIOS')),
    RegionMeta('X', 'Los Lagos', 13, ('LOS LAGOS', 'LOS_LAGOS')),
    RegionMeta('XI', 'Aysén', 14, ('AYSEN',)),
    RegionMeta('XII', 'Magallanes', 15, ('MAGALLANES',)),
)
REGION_BY_ROMAN: dict[str, RegionMeta] = {r.roman: r for r in REGIONS}

COMUNAS: tuple[ComunaMeta, ...] = (
    ComunaMeta('XV', 'Arica', 'ARICA', 'ARICA'),
    ComunaMeta('XV', 'Camarones', 'CAMARONES', 'CAMARONES'),
    ComunaMeta('XV', 'General Lagos', 'GENERAL_LAGOS', 'GENERAL LAGOS'),
    ComunaMeta('XV', 'Putre', 'PUTRE', 'PUTRE'),
    ComunaMeta('I', 'Alto Hospicio', 'ALTO_HOSPICIO', 'ALTO HOSPICIO'),
    ComunaMeta('I', 'Camiña', 'CAMINA', 'CAMINA'),
    ComunaMeta('I', 'Colchane', 'COLCHANE', 'COLCHANE'),
    ComunaMeta('I', 'Huara', 'HUARA', 'HUARA'),
    ComunaMeta('I', 'Iquique', 'IQUIQUE', 'IQUIQUE'),
    ComunaMeta('I', 'Pica', 'PICA', 'PICA'),
    ComunaMeta('I', 'Pozo Almonte', 'POZO_ALMONTE', 'POZO ALMONTE'),
    ComunaMeta('II', 'Antofagasta', 'ANTOFAGASTA', 'ANTOFAGASTA'),
    ComunaMeta('II', 'Calama', 'CALAMA', 'CALAMA'),
    ComunaMeta('II', 'María Elena', 'MARIA_ELENA', 'MARIA ELENA'),
    ComunaMeta('II', 'Mejillones', 'MEJILLONES', 'MEJILLONES'),
    ComunaMeta('II', 'Ollague', 'OLLAGUE', 'OLLAGUE'),
    ComunaMeta('II', 'San Pedro de Atacama', 'SAN_PEDRO_DE_ATACAMA', 'SAN PEDRO DE ATACAMA'),
    ComunaMeta('II', 'Sierra Gorda', 'SIERRA_GORDA', 'SIERRA GORDA'),
    ComunaMeta('II', 'Taltal', 'TALTAL', 'TALTAL'),
    ComunaMeta('II', 'Tocopilla', 'TOCOPILLA', 'TOCOPILLA'),
    ComunaMeta('III', 'Alto del Carmen', 'ALTO_DEL_CARMEN', 'ALTO DEL CARMEN'),
    ComunaMeta('III', 'Caldera', 'CALDERA', 'CALDERA'),
    ComunaMeta('III', 'Chañaral', 'CHANARAL', 'CHANARAL'),
    ComunaMeta('III', 'Copiapó', 'COPIAPO', 'COPIAPO'),
    ComunaMeta('III', 'Diego de Almagro', 'DIEGO_DE_ALMAGRO', 'DIEGO DE ALMAGRO'),
    ComunaMeta('III', 'Freirina', 'FREIRINA', 'FREIRINA'),
    ComunaMeta('III', 'Huasco', 'HUASCO', 'HUASCO'),
    ComunaMeta('III', 'Tierra Amarilla', 'TIERRA_AMARILLA', 'TIERRA AMARILLA'),
    ComunaMeta('III', 'Vallenar', 'VALLENAR', 'VALLENAR'),
    ComunaMeta('IV', 'Andacollo', 'ANDACOLLO', 'ANDACOLLO'),
    ComunaMeta('IV', 'Canela', 'CANELA', 'CANELA'),
    ComunaMeta('IV', 'Combarbalá', 'COMBARBALA', 'COMBARBALA'),
    ComunaMeta('IV', 'Coquimbo', 'COQUIMBO', 'COQUIMBO'),
    ComunaMeta('IV', 'Illapel', 'ILLAPEL', 'ILLAPEL'),
    ComunaMeta('IV', 'La Higuera', 'LA_HIGUERA', 'LA HIGUERA'),
    ComunaMeta('IV', 'La Serena', 'LA_SERENA', 'LA SERENA'),
    ComunaMeta('IV', 'Los Vilos', 'LOS_VILOS', 'LOS VILOS'),
    ComunaMeta('IV', 'Monte Patria', 'MONTE_PATRIA', 'MONTE PATRIA'),
    ComunaMeta('IV', 'Ovalle', 'OVALLE', 'OVALLE'),
    ComunaMeta('IV', 'Paihuano', 'PAIHUANO', 'PAIHUANO'),
    ComunaMeta('IV', 'Punitaqui', 'PUNITAQUI', 'PUNITAQUI'),
    ComunaMeta('IV', 'Río Hurtado', 'RIO_HURTADO', 'RIO HURTADO'),
    ComunaMeta('IV', 'Salamanca', 'SALAMANCA', 'SALAMANCA'),
    ComunaMeta('IV', 'Vicuña', 'VICUNA', 'VICUNA'),
    ComunaMeta('V', 'Algarrobo', 'ALGARROBO', 'ALGARROBO'),
    ComunaMeta('V', 'Cabildo', 'CABILDO', 'CABILDO'),
    ComunaMeta('V', 'Calle Larga', 'CALLE_LARGA', 'CALLE LARGA'),
    ComunaMeta('V', 'Cartagena', 'CARTAGENA', 'CARTAGENA'),
    ComunaMeta('V', 'Casablanca', 'CASABLANCA', 'CASABLANCA'),
    ComunaMeta('V', 'Catemu', 'CATEMU', 'CATEMU'),
    ComunaMeta('V', 'Concón', 'CONCON', 'CONCON'),
    ComunaMeta('V', 'El Quisco', 'EL_QUISCO', 'EL QUISCO'),
    ComunaMeta('V', 'El Tabo', 'EL_TABO', 'EL TABO'),
    ComunaMeta('V', 'Hijuelas', 'HIJUELAS', 'HIJUELAS'),
    ComunaMeta('V', 'Isla de Pascua', 'ISLA_DE_PASCUA', 'ISLA DE PASCUA'),
    ComunaMeta('V', 'Juan Fernández', 'JUAN_FERNANDEZ', 'JUAN FERNANDEZ'),
    ComunaMeta('V', 'La Calera', 'LA_CALERA', 'LA CALERA'),
    ComunaMeta('V', 'La Cruz', 'LA_CRUZ', 'LA CRUZ'),
    ComunaMeta('V', 'La Ligua', 'LA_LIGUA', 'LA LIGUA'),
    ComunaMeta('V', 'Limache', 'LIMACHE', 'LIMACHE'),
    ComunaMeta('V', 'Llaillay', 'LLAILLAY', 'LLAILLAY'),
    ComunaMeta('V', 'Los Andes', 'LOS_ANDES', 'LOS ANDES'),
    ComunaMeta('V', 'Nogales', 'NOGALES', 'NOGALES'),
    ComunaMeta('V', 'Olmué', 'OLMUE', 'OLMUE'),
    ComunaMeta('V', 'Panquehue', 'PANQUEHUE', 'PANQUEHUE'),
    ComunaMeta('V', 'Papudo', 'PAPUDO', 'PAPUDO'),
    ComunaMeta('V', 'Petorca', 'PETORCA', 'PETORCA'),
    ComunaMeta('V', 'Puchuncaví', 'PUCHUNCAVI', 'PUCHUNCAVI'),
    ComunaMeta('V', 'Putaendo', 'PUTAENDO', 'PUTAENDO'),
    ComunaMeta('V', 'Quillota', 'QUILLOTA', 'QUILLOTA'),
    ComunaMeta('V', 'Quilpué', 'QUILPUE', 'QUILPUE'),
    ComunaMeta('V', 'Quintero', 'QUINTERO', 'QUINTERO'),
    ComunaMeta('V', 'Rinconada', 'RINCONADA', 'RINCONADA'),
    ComunaMeta('V', 'Santa María', 'SANTA_MARIA', 'SANTA MARIA'),
    ComunaMeta('V', 'Santo Domingo', 'SANTO_DOMINGO', 'SANTO DOMINGO'),
    ComunaMeta('V', 'San Antonio', 'SAN_ANTONIO', 'SAN ANTONIO'),
    ComunaMeta('V', 'San Esteban', 'SAN_ESTEBAN', 'SAN ESTEBAN'),
    ComunaMeta('V', 'San Felipe', 'SAN_FELIPE', 'SAN FELIPE'),
    ComunaMeta('V', 'Valparaíso', 'VALPARAISO', 'VALPARAISO'),
    ComunaMeta('V', 'Villa Alemana', 'VILLA_ALEMANA', 'VILLA ALEMANA'),
    ComunaMeta('V', 'Viña del Mar', 'VINA_DEL_MAR', 'VINA DEL MAR'),
    ComunaMeta('V', 'Zapallar', 'ZAPALLAR', 'ZAPALLAR'),
    ComunaMeta('RM', 'Alhué', 'ALHUE', 'ALHUE'),
    ComunaMeta('RM', 'Buin', 'BUIN', 'BUIN'),
    ComunaMeta('RM', 'Calera de Tango', 'CALERA_DE_TANGO', 'CALERA DE TANGO'),
    ComunaMeta('RM', 'Cerrillos', 'CERRILLOS', 'CERRILLOS'),
    ComunaMeta('RM', 'Cerro Navia', 'CERRO_NAVIA', 'CERRO NAVIA'),
    ComunaMeta('RM', 'Colina', 'COLINA', 'COLINA'),
    ComunaMeta('RM', 'Conchalí', 'CONCHALI', 'CONCHALI'),
    ComunaMeta('RM', 'Curacaví', 'CURACAVI', 'CURACAVI'),
    ComunaMeta('RM', 'El Bosque', 'EL_BOSQUE', 'EL BOSQUE'),
    ComunaMeta('RM', 'El Monte', 'EL_MONTE', 'EL MONTE'),
    ComunaMeta('RM', 'Estación Central', 'ESTACION_CENTRAL', 'ESTACION CENTRAL'),
    ComunaMeta('RM', 'Huechuraba', 'HUECHURABA', 'HUECHURABA'),
    ComunaMeta('RM', 'Independencia', 'INDEPENDENCIA', 'INDEPENDENCIA'),
    ComunaMeta('RM', 'Isla de Maipo', 'ISLA_DE_MAIPO', 'ISLA DE MAIPO'),
    ComunaMeta('RM', 'Lampa', 'LAMPA', 'LAMPA'),
    ComunaMeta('RM', 'Las Condes', 'LAS_CONDES', 'LAS CONDES'),
    ComunaMeta('RM', 'La Cisterna', 'LA_CISTERNA', 'LA CISTERNA'),
    ComunaMeta('RM', 'La Florida', 'LA_FLORIDA', 'LA FLORIDA'),
    ComunaMeta('RM', 'La Granja', 'LA_GRANJA', 'LA GRANJA'),
    ComunaMeta('RM', 'La Pintana', 'LA_PINTANA', 'LA PINTANA'),
    ComunaMeta('RM', 'La Reina', 'LA_REINA', 'LA REINA'),
    ComunaMeta('RM', 'Lo Barnechea', 'LO_BARNECHEA', 'LO BARNECHEA'),
    ComunaMeta('RM', 'Lo Espejo', 'LO_ESPEJO', 'LO ESPEJO'),
    ComunaMeta('RM', 'Lo Prado', 'LO_PRADO', 'LO PRADO'),
    ComunaMeta('RM', 'Macul', 'MACUL', 'MACUL'),
    ComunaMeta('RM', 'Maipú', 'MAIPU', 'MAIPU'),
    ComunaMeta('RM', 'María Pinto', 'MARIA_PINTO', 'MARIA PINTO'),
    ComunaMeta('RM', 'Melipilla', 'MELIPILLA', 'MELIPILLA'),
    ComunaMeta('RM', 'Ñuñoa', 'NUNOA', 'NUNOA'),
    ComunaMeta('RM', 'Padre Hurtado', 'PADRE_HURTADO', 'PADRE HURTADO'),
    ComunaMeta('RM', 'Paine', 'PAINE', 'PAINE'),
    ComunaMeta('RM', 'Pedro Aguirre Cerda', 'PEDRO_AGUIRRE_CERDA', 'PEDRO AGUIRRE CERDA'),
    ComunaMeta('RM', 'Peñaflor', 'PENAFLOR', 'PENAFLOR'),
    ComunaMeta('RM', 'Peñalolén', 'PENALOLEN', 'PENALOLEN'),
    ComunaMeta('RM', 'Pirque', 'PIRQUE', 'PIRQUE'),
    ComunaMeta('RM', 'Providencia', 'PROVIDENCIA', 'PROVIDENCIA'),
    ComunaMeta('RM', 'Pudahuel', 'PUDAHUEL', 'PUDAHUEL'),
    ComunaMeta('RM', 'Puente Alto', 'PUENTE_ALTO', 'PUENTE ALTO'),
    ComunaMeta('RM', 'Quilicura', 'QUILICURA', 'QUILICURA'),
    ComunaMeta('RM', 'Quinta Normal', 'QUINTA_NORMAL', 'QUINTA NORMAL'),
    ComunaMeta('RM', 'Recoleta', 'RECOLETA', 'RECOLETA'),
    ComunaMeta('RM', 'Renca', 'RENCA', 'RENCA'),
    ComunaMeta('RM', 'Santiago Centro', 'SANTIAGO_CENTRO', 'SANTIAGO CENTRO'),
    ComunaMeta('RM', 'Santiago Oeste', 'SANTIAGO_OESTE', 'SANTIAGO OESTE'),
    ComunaMeta('RM', 'Santiago Sur', 'SANTIAGO_SUR', 'SANTIAGO SUR'),
    ComunaMeta('RM', 'San Bernardo', 'SAN_BERNARDO', 'SAN BERNARDO'),
    ComunaMeta('RM', 'San Joaquín', 'SAN_JOAQUIN', 'SAN JOAQUIN'),
    ComunaMeta('RM', 'San José de Maipo', 'SAN_JOSE_DE_MAIPO', 'SAN JOSE DE MAIPO'),
    ComunaMeta('RM', 'San Miguel', 'SAN_MIGUEL', 'SAN MIGUEL'),
    ComunaMeta('RM', 'San Pedro', 'SAN_PEDRO', 'SAN PEDRO'),
    ComunaMeta('RM', 'San Ramón', 'SAN_RAMON', 'SAN RAMON'),
    ComunaMeta('RM', 'Talagante', 'TALAGANTE', 'TALAGANTE'),
    ComunaMeta('RM', 'Tiltil', 'TILTIL', 'TILTIL'),
    ComunaMeta('RM', 'Vitacura', 'VITACURA', 'VITACURA'),
    ComunaMeta('VI', 'Chépica', 'CHEPICA', 'CHEPICA'),
    ComunaMeta('VI', 'Chimbarongo', 'CHIMBARONGO', 'CHIMBARONGO'),
    ComunaMeta('VI', 'Codegua', 'CODEGUA', 'CODEGUA'),
    ComunaMeta('VI', 'Coinco', 'COINCO', 'COINCO'),
    ComunaMeta('VI', 'Coltauco', 'COLTAUCO', 'COLTAUCO'),
    ComunaMeta('VI', 'Doñihue', 'DONIHUE', 'DONIHUE'),
    ComunaMeta('VI', 'Graneros', 'GRANEROS', 'GRANEROS'),
    ComunaMeta('VI', 'Las Cabras', 'LAS_CABRAS', 'LAS CABRAS'),
    ComunaMeta('VI', 'La Estrella', 'LA_ESTRELLA', 'LA ESTRELLA'),
    ComunaMeta('VI', 'Litueche', 'LITUECHE', 'LITUECHE'),
    ComunaMeta('VI', 'Lolol', 'LOLOL', 'LOLOL'),
    ComunaMeta('VI', 'Machalí', 'MACHALI', 'MACHALI'),
    ComunaMeta('VI', 'Malloa', 'MALLOA', 'MALLOA'),
    ComunaMeta('VI', 'Marchigue', 'MARCHIGUE', 'MARCHIGUE'),
    ComunaMeta('VI', 'Mostazal', 'MOSTAZAL', 'MOSTAZAL'),
    ComunaMeta('VI', 'Nancagua', 'NANCAGUA', 'NANCAGUA'),
    ComunaMeta('VI', 'Navidad', 'NAVIDAD', 'NAVIDAD'),
    ComunaMeta('VI', 'Olivar', 'OLIVAR', 'OLIVAR'),
    ComunaMeta('VI', 'Palmilla', 'PALMILLA', 'PALMILLA'),
    ComunaMeta('VI', 'Paredones', 'PAREDONES', 'PAREDONES'),
    ComunaMeta('VI', 'Peralillo', 'PERALILLO', 'PERALILLO'),
    ComunaMeta('VI', 'Peumo', 'PEUMO', 'PEUMO'),
    ComunaMeta('VI', 'Pichidegua', 'PICHIDEGUA', 'PICHIDEGUA'),
    ComunaMeta('VI', 'Pichilemu', 'PICHILEMU', 'PICHILEMU'),
    ComunaMeta('VI', 'Placilla', 'PLACILLA', 'PLACILLA'),
    ComunaMeta('VI', 'Pumanque', 'PUMANQUE', 'PUMANQUE'),
    ComunaMeta('VI', 'Quinta de Tilcoco', 'QUINTA_DE_TILCOCO', 'QUINTA DE TILCOCO'),
    ComunaMeta('VI', 'Rancagua', 'RANCAGUA', 'RANCAGUA'),
    ComunaMeta('VI', 'Rengo', 'RENGO', 'RENGO'),
    ComunaMeta('VI', 'Requínoa', 'REQUINOA', 'REQUINOA'),
    ComunaMeta('VI', 'Santa Cruz', 'SANTA_CRUZ', 'SANTA CRUZ'),
    ComunaMeta('VI', 'San Fernando', 'SAN_FERNANDO', 'SAN FERNANDO'),
    ComunaMeta('VI', 'San Vicente de Tagua Tagua', 'SAN_VICENTE_DE_TAGUA_TAGUA', 'SAN VICENTE DE TAGUA TAGUA'),
    ComunaMeta('VII', 'Cauquenes', 'CAUQUENES', 'CAUQUENES'),
    ComunaMeta('VII', 'Chanco', 'CHANCO', 'CHANCO'),
    ComunaMeta('VII', 'Colbún', 'COLBUN', 'COLBUN'),
    ComunaMeta('VII', 'Constitución', 'CONSTITUCION', 'CONSTITUCION'),
    ComunaMeta('VII', 'Curepto', 'CUREPTO', 'CUREPTO'),
    ComunaMeta('VII', 'Curicó', 'CURICO', 'CURICO'),
    ComunaMeta('VII', 'Empedrado', 'EMPEDRADO', 'EMPEDRADO'),
    ComunaMeta('VII', 'Hualañé', 'HUALANE', 'HUALANE'),
    ComunaMeta('VII', 'Licantén', 'LICANTEN', 'LICANTEN'),
    ComunaMeta('VII', 'Linares', 'LINARES', 'LINARES'),
    ComunaMeta('VII', 'Longaví', 'LONGAVI', 'LONGAVI'),
    ComunaMeta('VII', 'Maule', 'MAULE', 'MAULE'),
    ComunaMeta('VII', 'Molina', 'MOLINA', 'MOLINA'),
    ComunaMeta('VII', 'Parral', 'PARRAL', 'PARRAL'),
    ComunaMeta('VII', 'Pelarco', 'PELARCO', 'PELARCO'),
    ComunaMeta('VII', 'Pelluhue', 'PELLUHUE', 'PELLUHUE'),
    ComunaMeta('VII', 'Pencahue', 'PENCAHUE', 'PENCAHUE'),
    ComunaMeta('VII', 'Rauco', 'RAUCO', 'RAUCO'),
    ComunaMeta('VII', 'Retiro', 'RETIRO', 'RETIRO'),
    ComunaMeta('VII', 'Río Claro', 'RIO_CLARO', 'RIO CLARO'),
    ComunaMeta('VII', 'Romeral', 'ROMERAL', 'ROMERAL'),
    ComunaMeta('VII', 'Sagrada Familia', 'SAGRADA_FAMILIA', 'SAGRADA FAMILIA'),
    ComunaMeta('VII', 'San Clemente', 'SAN_CLEMENTE', 'SAN CLEMENTE'),
    ComunaMeta('VII', 'San Javier', 'SAN_JAVIER', 'SAN JAVIER'),
    ComunaMeta('VII', 'San Rafael', 'SAN_RAFAEL', 'SAN RAFAEL'),
    ComunaMeta('VII', 'Talca', 'TALCA', 'TALCA'),
    ComunaMeta('VII', 'Teno', 'TENO', 'TENO'),
    ComunaMeta('VII', 'Vichuquén', 'VICHUQUEN', 'VICHUQUEN'),
    ComunaMeta('VII', 'Villa Alegre', 'VILLA_ALEGRE', 'VILLA ALEGRE'),
    ComunaMeta('VII', 'Yerbas Buenas', 'YERBAS_BUENAS', 'YERBAS BUENAS'),
    ComunaMeta('XVI', 'Bulnes', 'BULNES', 'BULNES'),
    ComunaMeta('XVI', 'Chillán', 'CHILLAN', 'CHILLAN'),
    ComunaMeta('XVI', 'Chillán Viejo', 'CHILLAN_VIEJO', 'CHILLAN VIEJO'),
    ComunaMeta('XVI', 'Cobquecura', 'COBQUECURA', 'COBQUECURA'),
    ComunaMeta('XVI', 'Coelemu', 'COELEMU', 'COELEMU'),
    ComunaMeta('XVI', 'Coihueco', 'COIHUECO', 'COIHUECO'),
    ComunaMeta('XVI', 'El Carmen', 'EL_CARMEN', 'EL CARMEN'),
    ComunaMeta('XVI', 'Ninhue', 'NINHUE', 'NINHUE'),
    ComunaMeta('XVI', 'Ñiquén', 'NIQUEN', 'NIQUEN'),
    ComunaMeta('XVI', 'Pemuco', 'PEMUCO', 'PEMUCO'),
    ComunaMeta('XVI', 'Pinto', 'PINTO', 'PINTO'),
    ComunaMeta('XVI', 'Portezuelo', 'PORTEZUELO', 'PORTEZUELO'),
    ComunaMeta('XVI', 'Quillón', 'QUILLON', 'QUILLON'),
    ComunaMeta('XVI', 'Quirihue', 'QUIRIHUE', 'QUIRIHUE'),
    ComunaMeta('XVI', 'Ránquil', 'RANQUIL', 'RANQUIL'),
    ComunaMeta('XVI', 'San Carlos', 'SAN_CARLOS', 'SAN CARLOS'),
    ComunaMeta('XVI', 'San Fabián', 'SAN_FABIAN', 'SAN FABIAN'),
    ComunaMeta('XVI', 'San Ignacio', 'SAN_IGNACIO', 'SAN IGNACIO'),
    ComunaMeta('XVI', 'San Nicolás', 'SAN_NICOLAS', 'SAN NICOLAS'),
    ComunaMeta('XVI', 'Trehuaco', 'TREHUACO', 'TREHUACO'),
    ComunaMeta('XVI', 'Yungay', 'YUNGAY', 'YUNGAY'),
    ComunaMeta('VIII', 'Alto Biobío', 'ALTO_BIOBIO', 'ALTO BIOBIO'),
    ComunaMeta('VIII', 'Antuco', 'ANTUCO', 'ANTUCO'),
    ComunaMeta('VIII', 'Arauco', 'ARAUCO', 'ARAUCO'),
    ComunaMeta('VIII', 'Cabrero', 'CABRERO', 'CABRERO'),
    ComunaMeta('VIII', 'Cañete', 'CANETE', 'CANETE'),
    ComunaMeta('VIII', 'Chiguayante', 'CHIGUAYANTE', 'CHIGUAYANTE'),
    ComunaMeta('VIII', 'Concepción', 'CONCEPCION', 'CONCEPCION'),
    ComunaMeta('VIII', 'Contulmo', 'CONTULMO', 'CONTULMO'),
    ComunaMeta('VIII', 'Coronel', 'CORONEL', 'CORONEL'),
    ComunaMeta('VIII', 'Curanilahue', 'CURANILAHUE', 'CURANILAHUE'),
    ComunaMeta('VIII', 'Florida', 'FLORIDA', 'FLORIDA'),
    ComunaMeta('VIII', 'Hualpén', 'HUALPEN', 'HUALPEN'),
    ComunaMeta('VIII', 'Hualqui', 'HUALQUI', 'HUALQUI'),
    ComunaMeta('VIII', 'Laja', 'LAJA', 'LAJA'),
    ComunaMeta('VIII', 'Lebu', 'LEBU', 'LEBU'),
    ComunaMeta('VIII', 'Los Álamos', 'LOS_ALAMOS', 'LOS ALAMOS'),
    ComunaMeta('VIII', 'Los Ángeles', 'LOS_ANGELES', 'LOS ANGELES'),
    ComunaMeta('VIII', 'Lota', 'LOTA', 'LOTA'),
    ComunaMeta('VIII', 'Mulchén', 'MULCHEN', 'MULCHEN'),
    ComunaMeta('VIII', 'Nacimiento', 'NACIMIENTO', 'NACIMIENTO'),
    ComunaMeta('VIII', 'Negrete', 'NEGRETE', 'NEGRETE'),
    ComunaMeta('VIII', 'Penco', 'PENCO', 'PENCO'),
    ComunaMeta('VIII', 'Quilaco', 'QUILACO', 'QUILACO'),
    ComunaMeta('VIII', 'Quilleco', 'QUILLECO', 'QUILLECO'),
    ComunaMeta('VIII', 'Santa Bárbara', 'SANTA_BARBARA', 'SANTA BARBARA'),
    ComunaMeta('VIII', 'Santa Juana', 'SANTA_JUANA', 'SANTA JUANA'),
    ComunaMeta('VIII', 'San Pedro de la Paz', 'SAN_PEDRO_DE_LA_PAZ', 'SAN PEDRO DE LA PAZ'),
    ComunaMeta('VIII', 'San Rosendo', 'SAN_ROSENDO', 'SAN ROSENDO'),
    ComunaMeta('VIII', 'Talcahuano', 'TALCAHUANO', 'TALCAHUANO'),
    ComunaMeta('VIII', 'Tirúa', 'TIRUA', 'TIRUA'),
    ComunaMeta('VIII', 'Tomé', 'TOME', 'TOME'),
    ComunaMeta('VIII', 'Tucapel', 'TUCAPEL', 'TUCAPEL'),
    ComunaMeta('VIII', 'Yumbel', 'YUMBEL', 'YUMBEL'),
    ComunaMeta('IX', 'Angol', 'ANGOL', 'ANGOL'),
    ComunaMeta('IX', 'Carahue', 'CARAHUE', 'CARAHUE'),
    ComunaMeta('IX', 'Cholchol', 'CHOLCHOL', 'CHOLCHOL'),
    ComunaMeta('IX', 'Collipulli', 'COLLIPULLI', 'COLLIPULLI'),
    ComunaMeta('IX', 'Cunco', 'CUNCO', 'CUNCO'),
    ComunaMeta('IX', 'Curacautín', 'CURACAUTIN', 'CURACAUTIN'),
    ComunaMeta('IX', 'Curarrehue', 'CURARREHUE', 'CURARREHUE'),
    ComunaMeta('IX', 'Ercilla', 'ERCILLA', 'ERCILLA'),
    ComunaMeta('IX', 'Freire', 'FREIRE', 'FREIRE'),
    ComunaMeta('IX', 'Galvarino', 'GALVARINO', 'GALVARINO'),
    ComunaMeta('IX', 'Gorbea', 'GORBEA', 'GORBEA'),
    ComunaMeta('IX', 'Lautaro', 'LAUTARO', 'LAUTARO'),
    ComunaMeta('IX', 'Loncoche', 'LONCOCHE', 'LONCOCHE'),
    ComunaMeta('IX', 'Lonquimay', 'LONQUIMAY', 'LONQUIMAY'),
    ComunaMeta('IX', 'Los Sauces', 'LOS_SAUCES', 'LOS SAUCES'),
    ComunaMeta('IX', 'Lumaco', 'LUMACO', 'LUMACO'),
    ComunaMeta('IX', 'Melipeuco', 'MELIPEUCO', 'MELIPEUCO'),
    ComunaMeta('IX', 'Nueva Imperial', 'NUEVA_IMPERIAL', 'NUEVA IMPERIAL'),
    ComunaMeta('IX', 'Padre Las Casas', 'PADRE_LAS_CASAS', 'PADRE LAS CASAS'),
    ComunaMeta('IX', 'Perquenco', 'PERQUENCO', 'PERQUENCO'),
    ComunaMeta('IX', 'Pitrufquén', 'PITRUFQUEN', 'PITRUFQUEN'),
    ComunaMeta('IX', 'Pucón', 'PUCON', 'PUCON'),
    ComunaMeta('IX', 'Purén', 'PUREN', 'PUREN'),
    ComunaMeta('IX', 'Renaico', 'RENAICO', 'RENAICO'),
    ComunaMeta('IX', 'Saavedra', 'SAAVEDRA', 'SAAVEDRA'),
    ComunaMeta('IX', 'Temuco', 'TEMUCO', 'TEMUCO'),
    ComunaMeta('IX', 'Teodoro Schmidt', 'TEODORO_SCHMIDT', 'TEODORO SCHMIDT'),
    ComunaMeta('IX', 'Toltén', 'TOLTEN', 'TOLTEN'),
    ComunaMeta('IX', 'Traiguén', 'TRAIGUEN', 'TRAIGUEN'),
    ComunaMeta('IX', 'Victoria', 'VICTORIA', 'VICTORIA'),
    ComunaMeta('IX', 'Vilcún', 'VILCUN', 'VILCUN'),
    ComunaMeta('IX', 'Villarrica', 'VILLARRICA', 'VILLARRICA'),
    ComunaMeta('XIV', 'Corral', 'CORRAL', 'CORRAL'),
    ComunaMeta('XIV', 'Futrono', 'FUTRONO', 'FUTRONO'),
    ComunaMeta('XIV', 'Lago Ranco', 'LAGO_RANCO', 'LAGO RANCO'),
    ComunaMeta('XIV', 'Lanco', 'LANCO', 'LANCO'),
    ComunaMeta('XIV', 'La Unión', 'LA_UNION', 'LA UNION'),
    ComunaMeta('XIV', 'Los Lagos', 'LOS_LAGOS', 'LOS LAGOS'),
    ComunaMeta('XIV', 'Máfil', 'MAFIL', 'MAFIL'),
    ComunaMeta('XIV', 'Mariquina', 'MARIQUINA', 'MARIQUINA'),
    ComunaMeta('XIV', 'Paillaco', 'PAILLACO', 'PAILLACO'),
    ComunaMeta('XIV', 'Panguipulli', 'PANGUIPULLI', 'PANGUIPULLI'),
    ComunaMeta('XIV', 'Río Bueno', 'RIO_BUENO', 'RIO BUENO'),
    ComunaMeta('XIV', 'Valdivia', 'VALDIVIA', 'VALDIVIA'),
    ComunaMeta('X', 'Ancud', 'ANCUD', 'ANCUD'),
    ComunaMeta('X', 'Calbuco', 'CALBUCO', 'CALBUCO'),
    ComunaMeta('X', 'Castro', 'CASTRO', 'CASTRO'),
    ComunaMeta('X', 'Chaitén', 'CHAITEN', 'CHAITEN'),
    ComunaMeta('X', 'Chonchi', 'CHONCHI', 'CHONCHI'),
    ComunaMeta('X', 'Cochamó', 'COCHAMO', 'COCHAMO'),
    ComunaMeta('X', 'Curaco de Vélez', 'CURACO_DE_VELEZ', 'CURACO DE VELEZ'),
    ComunaMeta('X', 'Dalcahue', 'DALCAHUE', 'DALCAHUE'),
    ComunaMeta('X', 'Fresia', 'FRESIA', 'FRESIA'),
    ComunaMeta('X', 'Frutillar', 'FRUTILLAR', 'FRUTILLAR'),
    ComunaMeta('X', 'Futaleufú', 'FUTALEUFU', 'FUTALEUFU'),
    ComunaMeta('X', 'Hualaihué', 'HUALAIHUE', 'HUALAIHUE'),
    ComunaMeta('X', 'Llanquihue', 'LLANQUIHUE', 'LLANQUIHUE'),
    ComunaMeta('X', 'Los Muermos', 'LOS_MUERMOS', 'LOS MUERMOS'),
    ComunaMeta('X', 'Maullín', 'MAULLIN', 'MAULLIN'),
    ComunaMeta('X', 'Osorno', 'OSORNO', 'OSORNO'),
    ComunaMeta('X', 'Palena', 'PALENA', 'PALENA'),
    ComunaMeta('X', 'Puerto Montt', 'PUERTO_MONTT', 'PUERTO MONTT'),
    ComunaMeta('X', 'Puerto Octay', 'PUERTO_OCTAY', 'PUERTO OCTAY'),
    ComunaMeta('X', 'Puerto Varas', 'PUERTO_VARAS', 'PUERTO VARAS'),
    ComunaMeta('X', 'Puqueldón', 'PUQUELDON', 'PUQUELDON'),
    ComunaMeta('X', 'Purranque', 'PURRANQUE', 'PURRANQUE'),
    ComunaMeta('X', 'Puyehue', 'PUYEHUE', 'PUYEHUE'),
    ComunaMeta('X', 'Queilén', 'QUEILEN', 'QUEILEN'),
    ComunaMeta('X', 'Quellón', 'QUELLON', 'QUELLON'),
    ComunaMeta('X', 'Quemchi', 'QUEMCHI', 'QUEMCHI'),
    ComunaMeta('X', 'Quinchao', 'QUINCHAO', 'QUINCHAO'),
    ComunaMeta('X', 'Río Negro', 'RIO_NEGRO', 'RIO NEGRO'),
    ComunaMeta('X', 'San Juan de la Costa', 'SAN_JUAN_DE_LA_COSTA', 'SAN JUAN DE LA COSTA'),
    ComunaMeta('X', 'San Pablo', 'SAN_PABLO', 'SAN PABLO'),
    ComunaMeta('XI', 'Aysén', 'AYSEN', 'AYSEN'),
    ComunaMeta('XI', 'Chile Chico', 'CHILE_CHICO', 'CHILE CHICO'),
    ComunaMeta('XI', 'Cisnes', 'CISNES', 'CISNES'),
    ComunaMeta('XI', 'Cochrane', 'COCHRANE', 'COCHRANE'),
    ComunaMeta('XI', 'Coyhaique', 'COYHAIQUE', 'COYHAIQUE'),
    ComunaMeta('XI', 'Guaitecas', 'GUAITECAS', 'GUAITECAS'),
    ComunaMeta('XI', 'Lago Verde', 'LAGO_VERDE', 'LAGO VERDE'),
    ComunaMeta('XI', 'O`Higgins', 'O_HIGGINS', 'O HIGGINS'),
    ComunaMeta('XI', 'Río Ibañez', 'RIO_IBANEZ', 'RIO IBANEZ'),
    ComunaMeta('XI', 'Tortel', 'TORTEL', 'TORTEL'),
    ComunaMeta('XII', 'Cabo de Hornos', 'CABO_DE_HORNOS', 'CABO DE HORNOS'),
    ComunaMeta('XII', 'Laguna Blanca', 'LAGUNA_BLANCA', 'LAGUNA BLANCA'),
    ComunaMeta('XII', 'Natales', 'NATALES', 'NATALES'),
    ComunaMeta('XII', 'Porvenir', 'PORVENIR', 'PORVENIR'),
    ComunaMeta('XII', 'Primavera', 'PRIMAVERA', 'PRIMAVERA'),
    ComunaMeta('XII', 'Punta Arenas', 'PUNTA_ARENAS', 'PUNTA ARENAS'),
    ComunaMeta('XII', 'Río Verde', 'RIO_VERDE', 'RIO VERDE'),
    ComunaMeta('XII', 'San Gregorio', 'SAN_GREGORIO', 'SAN GREGORIO'),
    ComunaMeta('XII', 'Timaukel', 'TIMAUKEL', 'TIMAUKEL'),
    ComunaMeta('XII', 'Torres del Paine', 'TORRES_DEL_PAINE', 'TORRES DEL PAINE'),
)

# Códigos numéricos SII -> Región (OJO: en SII 13xxx..16xxx son las 4 Direcciones Regionales de RM)
_SII_XV_CODES = {1101, 1106, 1301, 1302}
_SII_XIV_CODES = {10101, 10102, 10103, 10104, 10105, 10106, 10107, 10108, 10109, 10110, 10111, 10112}
_SII_XII_CODES = set()


def normalize_name(name: str) -> str:
    txt = unicodedata.normalize("NFKD", name or "")
    txt = "".join(ch for ch in txt if not unicodedata.combining(ch))
    return re.sub(r"[^A-Z0-9]+", " ", txt.upper()).strip()


def sii_slug(name: str) -> str:
    txt = (name or "").strip().translate(str.maketrans("áéíóúÁÉÍÓÚñÑ`", "AEIOUAEIOUNN ")).upper()
    txt = re.sub(r"\s+", "_", txt)
    return re.sub(r"_+", "_", txt).strip("_")


_BY_NORM: dict[str, list[ComunaMeta]] = {}
_BY_SII_CODE: dict[str, ComunaMeta] = {}
for _c in COMUNAS:
    _BY_NORM.setdefault(_c.norm, []).append(_c)
    _BY_SII_CODE[_c.sii_code] = _c


def region_for_sii_code(code: int, name: str = "") -> RegionMeta:
    """Resuelve la Región oficial (XV..XII) desde código numérico SII y nombre de comuna."""
    if name:
        hits = _BY_NORM.get(normalize_name(name))
        if hits and len(hits) == 1:
            return REGION_BY_ROMAN[hits[0].region]
    prefix = code // 1000
    if code in _SII_XV_CODES:
        return REGION_BY_ROMAN["XV"]
    if prefix == 1:
        return REGION_BY_ROMAN["I"]
    if prefix == 2:
        return REGION_BY_ROMAN["II"]
    if prefix == 3:
        return REGION_BY_ROMAN["III"]
    if prefix == 4:
        return REGION_BY_ROMAN["IV"]
    if prefix == 5:
        return REGION_BY_ROMAN["V"]
    if prefix == 6:
        return REGION_BY_ROMAN["VI"]
    if prefix == 7:
        return REGION_BY_ROMAN["VII"]
    if 8400 <= code <= 8499:
        return REGION_BY_ROMAN["XVI"]
    if prefix == 8:
        return REGION_BY_ROMAN["VIII"]
    if prefix == 9:
        return REGION_BY_ROMAN["IX"]
    if code in _SII_XIV_CODES or 10100 <= code <= 10199:
        return REGION_BY_ROMAN["XIV"]
    if prefix == 10:
        return REGION_BY_ROMAN["X"]
    if prefix == 11:
        return REGION_BY_ROMAN["XI"]
    if prefix == 12:
        return REGION_BY_ROMAN["XII"]
    if 13 <= prefix <= 16:
        return REGION_BY_ROMAN["RM"]
    return REGION_BY_ROMAN["RM"]


def find_comunas(queries: list[str]) -> list[ComunaMeta]:
    """Resuelve nombres flexibles o códigos REGION_COMUNA contra el catálogo nacional."""
    out: list[ComunaMeta] = []
    seen: set[str] = set()
    missing: list[str] = []
    for q in queries:
        slug = sii_slug(q)
        if slug in _BY_SII_CODE:
            cm = _BY_SII_CODE[slug]
            if cm.sii_code not in seen:
                seen.add(cm.sii_code)
                out.append(cm)
            continue
        nk = normalize_name(q)
        hits = _BY_NORM.get(nk)
        if hits:
            for cm in hits:
                if cm.sii_code not in seen:
                    seen.add(cm.sii_code)
                    out.append(cm)
            continue
        missing.append(q)
    if missing:
        raise ValueError(f"Comuna(s) no encontradas en catálogo nacional SII: {', '.join(missing)}")
    return out


def comunas_by_region(roman: str) -> list[ComunaMeta]:
    r = roman.strip().upper()
    if r not in REGION_BY_ROMAN:
        raise ValueError(f"Región inválida: {roman}")
    return [c for c in COMUNAS if c.region == r]
