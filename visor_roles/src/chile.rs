//! Catálogo oficial de Chile (16 regiones y comunas SII, orden Norte -> Sur)
//! y proyecciones Transverse Mercator para todos los husos chilenos (19S, 18S, 17S, 12S).

use std::f64::consts::{FRAC_PI_2, FRAC_PI_4};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionMeta {
    pub roman: &'static str,
    pub name: &'static str,
    pub order: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComunaMeta {
    pub region_idx: u8,
    pub name: &'static str,
    pub slug: &'static str,
    pub norm: &'static str,
}

impl ComunaMeta {
    #[allow(dead_code)]
    pub fn sii_code(&self) -> String {
        format!("{}_{}", REGIONS[self.region_idx as usize].roman, self.slug)
    }
}

pub const REGIONS: &[RegionMeta] = &[
    RegionMeta { roman: "XV", name: "Arica y Parinacota", order: 0 },
    RegionMeta { roman: "I", name: "Tarapacá", order: 1 },
    RegionMeta { roman: "II", name: "Antofagasta", order: 2 },
    RegionMeta { roman: "III", name: "Atacama", order: 3 },
    RegionMeta { roman: "IV", name: "Coquimbo", order: 4 },
    RegionMeta { roman: "V", name: "Valparaíso", order: 5 },
    RegionMeta { roman: "RM", name: "Metropolitana", order: 6 },
    RegionMeta { roman: "VI", name: "O'Higgins", order: 7 },
    RegionMeta { roman: "VII", name: "Maule", order: 8 },
    RegionMeta { roman: "XVI", name: "Ñuble", order: 9 },
    RegionMeta { roman: "VIII", name: "Biobío", order: 10 },
    RegionMeta { roman: "IX", name: "La Araucanía", order: 11 },
    RegionMeta { roman: "XIV", name: "Los Ríos", order: 12 },
    RegionMeta { roman: "X", name: "Los Lagos", order: 13 },
    RegionMeta { roman: "XI", name: "Aysén", order: 14 },
    RegionMeta { roman: "XII", name: "Magallanes", order: 15 },
];

pub const COMUNAS: &[ComunaMeta] = &[
    ComunaMeta { region_idx: 0, name: "Arica", slug: "ARICA", norm: "ARICA" },
    ComunaMeta { region_idx: 0, name: "Camarones", slug: "CAMARONES", norm: "CAMARONES" },
    ComunaMeta { region_idx: 0, name: "General Lagos", slug: "GENERAL_LAGOS", norm: "GENERAL LAGOS" },
    ComunaMeta { region_idx: 0, name: "Putre", slug: "PUTRE", norm: "PUTRE" },
    ComunaMeta { region_idx: 1, name: "Alto Hospicio", slug: "ALTO_HOSPICIO", norm: "ALTO HOSPICIO" },
    ComunaMeta { region_idx: 1, name: "Camiña", slug: "CAMINA", norm: "CAMINA" },
    ComunaMeta { region_idx: 1, name: "Colchane", slug: "COLCHANE", norm: "COLCHANE" },
    ComunaMeta { region_idx: 1, name: "Huara", slug: "HUARA", norm: "HUARA" },
    ComunaMeta { region_idx: 1, name: "Iquique", slug: "IQUIQUE", norm: "IQUIQUE" },
    ComunaMeta { region_idx: 1, name: "Pica", slug: "PICA", norm: "PICA" },
    ComunaMeta { region_idx: 1, name: "Pozo Almonte", slug: "POZO_ALMONTE", norm: "POZO ALMONTE" },
    ComunaMeta { region_idx: 2, name: "Antofagasta", slug: "ANTOFAGASTA", norm: "ANTOFAGASTA" },
    ComunaMeta { region_idx: 2, name: "Calama", slug: "CALAMA", norm: "CALAMA" },
    ComunaMeta { region_idx: 2, name: "María Elena", slug: "MARIA_ELENA", norm: "MARIA ELENA" },
    ComunaMeta { region_idx: 2, name: "Mejillones", slug: "MEJILLONES", norm: "MEJILLONES" },
    ComunaMeta { region_idx: 2, name: "Ollague", slug: "OLLAGUE", norm: "OLLAGUE" },
    ComunaMeta { region_idx: 2, name: "San Pedro de Atacama", slug: "SAN_PEDRO_DE_ATACAMA", norm: "SAN PEDRO DE ATACAMA" },
    ComunaMeta { region_idx: 2, name: "Sierra Gorda", slug: "SIERRA_GORDA", norm: "SIERRA GORDA" },
    ComunaMeta { region_idx: 2, name: "Taltal", slug: "TALTAL", norm: "TALTAL" },
    ComunaMeta { region_idx: 2, name: "Tocopilla", slug: "TOCOPILLA", norm: "TOCOPILLA" },
    ComunaMeta { region_idx: 3, name: "Alto del Carmen", slug: "ALTO_DEL_CARMEN", norm: "ALTO DEL CARMEN" },
    ComunaMeta { region_idx: 3, name: "Caldera", slug: "CALDERA", norm: "CALDERA" },
    ComunaMeta { region_idx: 3, name: "Chañaral", slug: "CHANARAL", norm: "CHANARAL" },
    ComunaMeta { region_idx: 3, name: "Copiapó", slug: "COPIAPO", norm: "COPIAPO" },
    ComunaMeta { region_idx: 3, name: "Diego de Almagro", slug: "DIEGO_DE_ALMAGRO", norm: "DIEGO DE ALMAGRO" },
    ComunaMeta { region_idx: 3, name: "Freirina", slug: "FREIRINA", norm: "FREIRINA" },
    ComunaMeta { region_idx: 3, name: "Huasco", slug: "HUASCO", norm: "HUASCO" },
    ComunaMeta { region_idx: 3, name: "Tierra Amarilla", slug: "TIERRA_AMARILLA", norm: "TIERRA AMARILLA" },
    ComunaMeta { region_idx: 3, name: "Vallenar", slug: "VALLENAR", norm: "VALLENAR" },
    ComunaMeta { region_idx: 4, name: "Andacollo", slug: "ANDACOLLO", norm: "ANDACOLLO" },
    ComunaMeta { region_idx: 4, name: "Canela", slug: "CANELA", norm: "CANELA" },
    ComunaMeta { region_idx: 4, name: "Combarbalá", slug: "COMBARBALA", norm: "COMBARBALA" },
    ComunaMeta { region_idx: 4, name: "Coquimbo", slug: "COQUIMBO", norm: "COQUIMBO" },
    ComunaMeta { region_idx: 4, name: "Illapel", slug: "ILLAPEL", norm: "ILLAPEL" },
    ComunaMeta { region_idx: 4, name: "La Higuera", slug: "LA_HIGUERA", norm: "LA HIGUERA" },
    ComunaMeta { region_idx: 4, name: "La Serena", slug: "LA_SERENA", norm: "LA SERENA" },
    ComunaMeta { region_idx: 4, name: "Los Vilos", slug: "LOS_VILOS", norm: "LOS VILOS" },
    ComunaMeta { region_idx: 4, name: "Monte Patria", slug: "MONTE_PATRIA", norm: "MONTE PATRIA" },
    ComunaMeta { region_idx: 4, name: "Ovalle", slug: "OVALLE", norm: "OVALLE" },
    ComunaMeta { region_idx: 4, name: "Paihuano", slug: "PAIHUANO", norm: "PAIHUANO" },
    ComunaMeta { region_idx: 4, name: "Punitaqui", slug: "PUNITAQUI", norm: "PUNITAQUI" },
    ComunaMeta { region_idx: 4, name: "Río Hurtado", slug: "RIO_HURTADO", norm: "RIO HURTADO" },
    ComunaMeta { region_idx: 4, name: "Salamanca", slug: "SALAMANCA", norm: "SALAMANCA" },
    ComunaMeta { region_idx: 4, name: "Vicuña", slug: "VICUNA", norm: "VICUNA" },
    ComunaMeta { region_idx: 5, name: "Algarrobo", slug: "ALGARROBO", norm: "ALGARROBO" },
    ComunaMeta { region_idx: 5, name: "Cabildo", slug: "CABILDO", norm: "CABILDO" },
    ComunaMeta { region_idx: 5, name: "Calle Larga", slug: "CALLE_LARGA", norm: "CALLE LARGA" },
    ComunaMeta { region_idx: 5, name: "Cartagena", slug: "CARTAGENA", norm: "CARTAGENA" },
    ComunaMeta { region_idx: 5, name: "Casablanca", slug: "CASABLANCA", norm: "CASABLANCA" },
    ComunaMeta { region_idx: 5, name: "Catemu", slug: "CATEMU", norm: "CATEMU" },
    ComunaMeta { region_idx: 5, name: "Concón", slug: "CONCON", norm: "CONCON" },
    ComunaMeta { region_idx: 5, name: "El Quisco", slug: "EL_QUISCO", norm: "EL QUISCO" },
    ComunaMeta { region_idx: 5, name: "El Tabo", slug: "EL_TABO", norm: "EL TABO" },
    ComunaMeta { region_idx: 5, name: "Hijuelas", slug: "HIJUELAS", norm: "HIJUELAS" },
    ComunaMeta { region_idx: 5, name: "Isla de Pascua", slug: "ISLA_DE_PASCUA", norm: "ISLA DE PASCUA" },
    ComunaMeta { region_idx: 5, name: "Juan Fernández", slug: "JUAN_FERNANDEZ", norm: "JUAN FERNANDEZ" },
    ComunaMeta { region_idx: 5, name: "La Calera", slug: "LA_CALERA", norm: "LA CALERA" },
    ComunaMeta { region_idx: 5, name: "La Cruz", slug: "LA_CRUZ", norm: "LA CRUZ" },
    ComunaMeta { region_idx: 5, name: "La Ligua", slug: "LA_LIGUA", norm: "LA LIGUA" },
    ComunaMeta { region_idx: 5, name: "Limache", slug: "LIMACHE", norm: "LIMACHE" },
    ComunaMeta { region_idx: 5, name: "Llaillay", slug: "LLAILLAY", norm: "LLAILLAY" },
    ComunaMeta { region_idx: 5, name: "Los Andes", slug: "LOS_ANDES", norm: "LOS ANDES" },
    ComunaMeta { region_idx: 5, name: "Nogales", slug: "NOGALES", norm: "NOGALES" },
    ComunaMeta { region_idx: 5, name: "Olmué", slug: "OLMUE", norm: "OLMUE" },
    ComunaMeta { region_idx: 5, name: "Panquehue", slug: "PANQUEHUE", norm: "PANQUEHUE" },
    ComunaMeta { region_idx: 5, name: "Papudo", slug: "PAPUDO", norm: "PAPUDO" },
    ComunaMeta { region_idx: 5, name: "Petorca", slug: "PETORCA", norm: "PETORCA" },
    ComunaMeta { region_idx: 5, name: "Puchuncaví", slug: "PUCHUNCAVI", norm: "PUCHUNCAVI" },
    ComunaMeta { region_idx: 5, name: "Putaendo", slug: "PUTAENDO", norm: "PUTAENDO" },
    ComunaMeta { region_idx: 5, name: "Quillota", slug: "QUILLOTA", norm: "QUILLOTA" },
    ComunaMeta { region_idx: 5, name: "Quilpué", slug: "QUILPUE", norm: "QUILPUE" },
    ComunaMeta { region_idx: 5, name: "Quintero", slug: "QUINTERO", norm: "QUINTERO" },
    ComunaMeta { region_idx: 5, name: "Rinconada", slug: "RINCONADA", norm: "RINCONADA" },
    ComunaMeta { region_idx: 5, name: "Santa María", slug: "SANTA_MARIA", norm: "SANTA MARIA" },
    ComunaMeta { region_idx: 5, name: "Santo Domingo", slug: "SANTO_DOMINGO", norm: "SANTO DOMINGO" },
    ComunaMeta { region_idx: 5, name: "San Antonio", slug: "SAN_ANTONIO", norm: "SAN ANTONIO" },
    ComunaMeta { region_idx: 5, name: "San Esteban", slug: "SAN_ESTEBAN", norm: "SAN ESTEBAN" },
    ComunaMeta { region_idx: 5, name: "San Felipe", slug: "SAN_FELIPE", norm: "SAN FELIPE" },
    ComunaMeta { region_idx: 5, name: "Valparaíso", slug: "VALPARAISO", norm: "VALPARAISO" },
    ComunaMeta { region_idx: 5, name: "Villa Alemana", slug: "VILLA_ALEMANA", norm: "VILLA ALEMANA" },
    ComunaMeta { region_idx: 5, name: "Viña del Mar", slug: "VINA_DEL_MAR", norm: "VINA DEL MAR" },
    ComunaMeta { region_idx: 5, name: "Zapallar", slug: "ZAPALLAR", norm: "ZAPALLAR" },
    ComunaMeta { region_idx: 6, name: "Alhué", slug: "ALHUE", norm: "ALHUE" },
    ComunaMeta { region_idx: 6, name: "Buin", slug: "BUIN", norm: "BUIN" },
    ComunaMeta { region_idx: 6, name: "Calera de Tango", slug: "CALERA_DE_TANGO", norm: "CALERA DE TANGO" },
    ComunaMeta { region_idx: 6, name: "Cerrillos", slug: "CERRILLOS", norm: "CERRILLOS" },
    ComunaMeta { region_idx: 6, name: "Cerro Navia", slug: "CERRO_NAVIA", norm: "CERRO NAVIA" },
    ComunaMeta { region_idx: 6, name: "Colina", slug: "COLINA", norm: "COLINA" },
    ComunaMeta { region_idx: 6, name: "Conchalí", slug: "CONCHALI", norm: "CONCHALI" },
    ComunaMeta { region_idx: 6, name: "Curacaví", slug: "CURACAVI", norm: "CURACAVI" },
    ComunaMeta { region_idx: 6, name: "El Bosque", slug: "EL_BOSQUE", norm: "EL BOSQUE" },
    ComunaMeta { region_idx: 6, name: "El Monte", slug: "EL_MONTE", norm: "EL MONTE" },
    ComunaMeta { region_idx: 6, name: "Estación Central", slug: "ESTACION_CENTRAL", norm: "ESTACION CENTRAL" },
    ComunaMeta { region_idx: 6, name: "Huechuraba", slug: "HUECHURABA", norm: "HUECHURABA" },
    ComunaMeta { region_idx: 6, name: "Independencia", slug: "INDEPENDENCIA", norm: "INDEPENDENCIA" },
    ComunaMeta { region_idx: 6, name: "Isla de Maipo", slug: "ISLA_DE_MAIPO", norm: "ISLA DE MAIPO" },
    ComunaMeta { region_idx: 6, name: "Lampa", slug: "LAMPA", norm: "LAMPA" },
    ComunaMeta { region_idx: 6, name: "Las Condes", slug: "LAS_CONDES", norm: "LAS CONDES" },
    ComunaMeta { region_idx: 6, name: "La Cisterna", slug: "LA_CISTERNA", norm: "LA CISTERNA" },
    ComunaMeta { region_idx: 6, name: "La Florida", slug: "LA_FLORIDA", norm: "LA FLORIDA" },
    ComunaMeta { region_idx: 6, name: "La Granja", slug: "LA_GRANJA", norm: "LA GRANJA" },
    ComunaMeta { region_idx: 6, name: "La Pintana", slug: "LA_PINTANA", norm: "LA PINTANA" },
    ComunaMeta { region_idx: 6, name: "La Reina", slug: "LA_REINA", norm: "LA REINA" },
    ComunaMeta { region_idx: 6, name: "Lo Barnechea", slug: "LO_BARNECHEA", norm: "LO BARNECHEA" },
    ComunaMeta { region_idx: 6, name: "Lo Espejo", slug: "LO_ESPEJO", norm: "LO ESPEJO" },
    ComunaMeta { region_idx: 6, name: "Lo Prado", slug: "LO_PRADO", norm: "LO PRADO" },
    ComunaMeta { region_idx: 6, name: "Macul", slug: "MACUL", norm: "MACUL" },
    ComunaMeta { region_idx: 6, name: "Maipú", slug: "MAIPU", norm: "MAIPU" },
    ComunaMeta { region_idx: 6, name: "María Pinto", slug: "MARIA_PINTO", norm: "MARIA PINTO" },
    ComunaMeta { region_idx: 6, name: "Melipilla", slug: "MELIPILLA", norm: "MELIPILLA" },
    ComunaMeta { region_idx: 6, name: "Ñuñoa", slug: "NUNOA", norm: "NUNOA" },
    ComunaMeta { region_idx: 6, name: "Padre Hurtado", slug: "PADRE_HURTADO", norm: "PADRE HURTADO" },
    ComunaMeta { region_idx: 6, name: "Paine", slug: "PAINE", norm: "PAINE" },
    ComunaMeta { region_idx: 6, name: "Pedro Aguirre Cerda", slug: "PEDRO_AGUIRRE_CERDA", norm: "PEDRO AGUIRRE CERDA" },
    ComunaMeta { region_idx: 6, name: "Peñaflor", slug: "PENAFLOR", norm: "PENAFLOR" },
    ComunaMeta { region_idx: 6, name: "Peñalolén", slug: "PENALOLEN", norm: "PENALOLEN" },
    ComunaMeta { region_idx: 6, name: "Pirque", slug: "PIRQUE", norm: "PIRQUE" },
    ComunaMeta { region_idx: 6, name: "Providencia", slug: "PROVIDENCIA", norm: "PROVIDENCIA" },
    ComunaMeta { region_idx: 6, name: "Pudahuel", slug: "PUDAHUEL", norm: "PUDAHUEL" },
    ComunaMeta { region_idx: 6, name: "Puente Alto", slug: "PUENTE_ALTO", norm: "PUENTE ALTO" },
    ComunaMeta { region_idx: 6, name: "Quilicura", slug: "QUILICURA", norm: "QUILICURA" },
    ComunaMeta { region_idx: 6, name: "Quinta Normal", slug: "QUINTA_NORMAL", norm: "QUINTA NORMAL" },
    ComunaMeta { region_idx: 6, name: "Recoleta", slug: "RECOLETA", norm: "RECOLETA" },
    ComunaMeta { region_idx: 6, name: "Renca", slug: "RENCA", norm: "RENCA" },
    ComunaMeta { region_idx: 6, name: "Santiago Centro", slug: "SANTIAGO_CENTRO", norm: "SANTIAGO CENTRO" },
    ComunaMeta { region_idx: 6, name: "Santiago Oeste", slug: "SANTIAGO_OESTE", norm: "SANTIAGO OESTE" },
    ComunaMeta { region_idx: 6, name: "Santiago Sur", slug: "SANTIAGO_SUR", norm: "SANTIAGO SUR" },
    ComunaMeta { region_idx: 6, name: "San Bernardo", slug: "SAN_BERNARDO", norm: "SAN BERNARDO" },
    ComunaMeta { region_idx: 6, name: "San Joaquín", slug: "SAN_JOAQUIN", norm: "SAN JOAQUIN" },
    ComunaMeta { region_idx: 6, name: "San José de Maipo", slug: "SAN_JOSE_DE_MAIPO", norm: "SAN JOSE DE MAIPO" },
    ComunaMeta { region_idx: 6, name: "San Miguel", slug: "SAN_MIGUEL", norm: "SAN MIGUEL" },
    ComunaMeta { region_idx: 6, name: "San Pedro", slug: "SAN_PEDRO", norm: "SAN PEDRO" },
    ComunaMeta { region_idx: 6, name: "San Ramón", slug: "SAN_RAMON", norm: "SAN RAMON" },
    ComunaMeta { region_idx: 6, name: "Talagante", slug: "TALAGANTE", norm: "TALAGANTE" },
    ComunaMeta { region_idx: 6, name: "Tiltil", slug: "TILTIL", norm: "TILTIL" },
    ComunaMeta { region_idx: 6, name: "Vitacura", slug: "VITACURA", norm: "VITACURA" },
    ComunaMeta { region_idx: 7, name: "Chépica", slug: "CHEPICA", norm: "CHEPICA" },
    ComunaMeta { region_idx: 7, name: "Chimbarongo", slug: "CHIMBARONGO", norm: "CHIMBARONGO" },
    ComunaMeta { region_idx: 7, name: "Codegua", slug: "CODEGUA", norm: "CODEGUA" },
    ComunaMeta { region_idx: 7, name: "Coinco", slug: "COINCO", norm: "COINCO" },
    ComunaMeta { region_idx: 7, name: "Coltauco", slug: "COLTAUCO", norm: "COLTAUCO" },
    ComunaMeta { region_idx: 7, name: "Doñihue", slug: "DONIHUE", norm: "DONIHUE" },
    ComunaMeta { region_idx: 7, name: "Graneros", slug: "GRANEROS", norm: "GRANEROS" },
    ComunaMeta { region_idx: 7, name: "Las Cabras", slug: "LAS_CABRAS", norm: "LAS CABRAS" },
    ComunaMeta { region_idx: 7, name: "La Estrella", slug: "LA_ESTRELLA", norm: "LA ESTRELLA" },
    ComunaMeta { region_idx: 7, name: "Litueche", slug: "LITUECHE", norm: "LITUECHE" },
    ComunaMeta { region_idx: 7, name: "Lolol", slug: "LOLOL", norm: "LOLOL" },
    ComunaMeta { region_idx: 7, name: "Machalí", slug: "MACHALI", norm: "MACHALI" },
    ComunaMeta { region_idx: 7, name: "Malloa", slug: "MALLOA", norm: "MALLOA" },
    ComunaMeta { region_idx: 7, name: "Marchigue", slug: "MARCHIGUE", norm: "MARCHIGUE" },
    ComunaMeta { region_idx: 7, name: "Mostazal", slug: "MOSTAZAL", norm: "MOSTAZAL" },
    ComunaMeta { region_idx: 7, name: "Nancagua", slug: "NANCAGUA", norm: "NANCAGUA" },
    ComunaMeta { region_idx: 7, name: "Navidad", slug: "NAVIDAD", norm: "NAVIDAD" },
    ComunaMeta { region_idx: 7, name: "Olivar", slug: "OLIVAR", norm: "OLIVAR" },
    ComunaMeta { region_idx: 7, name: "Palmilla", slug: "PALMILLA", norm: "PALMILLA" },
    ComunaMeta { region_idx: 7, name: "Paredones", slug: "PAREDONES", norm: "PAREDONES" },
    ComunaMeta { region_idx: 7, name: "Peralillo", slug: "PERALILLO", norm: "PERALILLO" },
    ComunaMeta { region_idx: 7, name: "Peumo", slug: "PEUMO", norm: "PEUMO" },
    ComunaMeta { region_idx: 7, name: "Pichidegua", slug: "PICHIDEGUA", norm: "PICHIDEGUA" },
    ComunaMeta { region_idx: 7, name: "Pichilemu", slug: "PICHILEMU", norm: "PICHILEMU" },
    ComunaMeta { region_idx: 7, name: "Placilla", slug: "PLACILLA", norm: "PLACILLA" },
    ComunaMeta { region_idx: 7, name: "Pumanque", slug: "PUMANQUE", norm: "PUMANQUE" },
    ComunaMeta { region_idx: 7, name: "Quinta de Tilcoco", slug: "QUINTA_DE_TILCOCO", norm: "QUINTA DE TILCOCO" },
    ComunaMeta { region_idx: 7, name: "Rancagua", slug: "RANCAGUA", norm: "RANCAGUA" },
    ComunaMeta { region_idx: 7, name: "Rengo", slug: "RENGO", norm: "RENGO" },
    ComunaMeta { region_idx: 7, name: "Requínoa", slug: "REQUINOA", norm: "REQUINOA" },
    ComunaMeta { region_idx: 7, name: "Santa Cruz", slug: "SANTA_CRUZ", norm: "SANTA CRUZ" },
    ComunaMeta { region_idx: 7, name: "San Fernando", slug: "SAN_FERNANDO", norm: "SAN FERNANDO" },
    ComunaMeta { region_idx: 7, name: "San Vicente de Tagua Tagua", slug: "SAN_VICENTE_DE_TAGUA_TAGUA", norm: "SAN VICENTE DE TAGUA TAGUA" },
    ComunaMeta { region_idx: 8, name: "Cauquenes", slug: "CAUQUENES", norm: "CAUQUENES" },
    ComunaMeta { region_idx: 8, name: "Chanco", slug: "CHANCO", norm: "CHANCO" },
    ComunaMeta { region_idx: 8, name: "Colbún", slug: "COLBUN", norm: "COLBUN" },
    ComunaMeta { region_idx: 8, name: "Constitución", slug: "CONSTITUCION", norm: "CONSTITUCION" },
    ComunaMeta { region_idx: 8, name: "Curepto", slug: "CUREPTO", norm: "CUREPTO" },
    ComunaMeta { region_idx: 8, name: "Curicó", slug: "CURICO", norm: "CURICO" },
    ComunaMeta { region_idx: 8, name: "Empedrado", slug: "EMPEDRADO", norm: "EMPEDRADO" },
    ComunaMeta { region_idx: 8, name: "Hualañé", slug: "HUALANE", norm: "HUALANE" },
    ComunaMeta { region_idx: 8, name: "Licantén", slug: "LICANTEN", norm: "LICANTEN" },
    ComunaMeta { region_idx: 8, name: "Linares", slug: "LINARES", norm: "LINARES" },
    ComunaMeta { region_idx: 8, name: "Longaví", slug: "LONGAVI", norm: "LONGAVI" },
    ComunaMeta { region_idx: 8, name: "Maule", slug: "MAULE", norm: "MAULE" },
    ComunaMeta { region_idx: 8, name: "Molina", slug: "MOLINA", norm: "MOLINA" },
    ComunaMeta { region_idx: 8, name: "Parral", slug: "PARRAL", norm: "PARRAL" },
    ComunaMeta { region_idx: 8, name: "Pelarco", slug: "PELARCO", norm: "PELARCO" },
    ComunaMeta { region_idx: 8, name: "Pelluhue", slug: "PELLUHUE", norm: "PELLUHUE" },
    ComunaMeta { region_idx: 8, name: "Pencahue", slug: "PENCAHUE", norm: "PENCAHUE" },
    ComunaMeta { region_idx: 8, name: "Rauco", slug: "RAUCO", norm: "RAUCO" },
    ComunaMeta { region_idx: 8, name: "Retiro", slug: "RETIRO", norm: "RETIRO" },
    ComunaMeta { region_idx: 8, name: "Río Claro", slug: "RIO_CLARO", norm: "RIO CLARO" },
    ComunaMeta { region_idx: 8, name: "Romeral", slug: "ROMERAL", norm: "ROMERAL" },
    ComunaMeta { region_idx: 8, name: "Sagrada Familia", slug: "SAGRADA_FAMILIA", norm: "SAGRADA FAMILIA" },
    ComunaMeta { region_idx: 8, name: "San Clemente", slug: "SAN_CLEMENTE", norm: "SAN CLEMENTE" },
    ComunaMeta { region_idx: 8, name: "San Javier", slug: "SAN_JAVIER", norm: "SAN JAVIER" },
    ComunaMeta { region_idx: 8, name: "San Rafael", slug: "SAN_RAFAEL", norm: "SAN RAFAEL" },
    ComunaMeta { region_idx: 8, name: "Talca", slug: "TALCA", norm: "TALCA" },
    ComunaMeta { region_idx: 8, name: "Teno", slug: "TENO", norm: "TENO" },
    ComunaMeta { region_idx: 8, name: "Vichuquén", slug: "VICHUQUEN", norm: "VICHUQUEN" },
    ComunaMeta { region_idx: 8, name: "Villa Alegre", slug: "VILLA_ALEGRE", norm: "VILLA ALEGRE" },
    ComunaMeta { region_idx: 8, name: "Yerbas Buenas", slug: "YERBAS_BUENAS", norm: "YERBAS BUENAS" },
    ComunaMeta { region_idx: 9, name: "Bulnes", slug: "BULNES", norm: "BULNES" },
    ComunaMeta { region_idx: 9, name: "Chillán", slug: "CHILLAN", norm: "CHILLAN" },
    ComunaMeta { region_idx: 9, name: "Chillán Viejo", slug: "CHILLAN_VIEJO", norm: "CHILLAN VIEJO" },
    ComunaMeta { region_idx: 9, name: "Cobquecura", slug: "COBQUECURA", norm: "COBQUECURA" },
    ComunaMeta { region_idx: 9, name: "Coelemu", slug: "COELEMU", norm: "COELEMU" },
    ComunaMeta { region_idx: 9, name: "Coihueco", slug: "COIHUECO", norm: "COIHUECO" },
    ComunaMeta { region_idx: 9, name: "El Carmen", slug: "EL_CARMEN", norm: "EL CARMEN" },
    ComunaMeta { region_idx: 9, name: "Ninhue", slug: "NINHUE", norm: "NINHUE" },
    ComunaMeta { region_idx: 9, name: "Ñiquén", slug: "NIQUEN", norm: "NIQUEN" },
    ComunaMeta { region_idx: 9, name: "Pemuco", slug: "PEMUCO", norm: "PEMUCO" },
    ComunaMeta { region_idx: 9, name: "Pinto", slug: "PINTO", norm: "PINTO" },
    ComunaMeta { region_idx: 9, name: "Portezuelo", slug: "PORTEZUELO", norm: "PORTEZUELO" },
    ComunaMeta { region_idx: 9, name: "Quillón", slug: "QUILLON", norm: "QUILLON" },
    ComunaMeta { region_idx: 9, name: "Quirihue", slug: "QUIRIHUE", norm: "QUIRIHUE" },
    ComunaMeta { region_idx: 9, name: "Ránquil", slug: "RANQUIL", norm: "RANQUIL" },
    ComunaMeta { region_idx: 9, name: "San Carlos", slug: "SAN_CARLOS", norm: "SAN CARLOS" },
    ComunaMeta { region_idx: 9, name: "San Fabián", slug: "SAN_FABIAN", norm: "SAN FABIAN" },
    ComunaMeta { region_idx: 9, name: "San Ignacio", slug: "SAN_IGNACIO", norm: "SAN IGNACIO" },
    ComunaMeta { region_idx: 9, name: "San Nicolás", slug: "SAN_NICOLAS", norm: "SAN NICOLAS" },
    ComunaMeta { region_idx: 9, name: "Trehuaco", slug: "TREHUACO", norm: "TREHUACO" },
    ComunaMeta { region_idx: 9, name: "Yungay", slug: "YUNGAY", norm: "YUNGAY" },
    ComunaMeta { region_idx: 10, name: "Alto Biobío", slug: "ALTO_BIOBIO", norm: "ALTO BIOBIO" },
    ComunaMeta { region_idx: 10, name: "Antuco", slug: "ANTUCO", norm: "ANTUCO" },
    ComunaMeta { region_idx: 10, name: "Arauco", slug: "ARAUCO", norm: "ARAUCO" },
    ComunaMeta { region_idx: 10, name: "Cabrero", slug: "CABRERO", norm: "CABRERO" },
    ComunaMeta { region_idx: 10, name: "Cañete", slug: "CANETE", norm: "CANETE" },
    ComunaMeta { region_idx: 10, name: "Chiguayante", slug: "CHIGUAYANTE", norm: "CHIGUAYANTE" },
    ComunaMeta { region_idx: 10, name: "Concepción", slug: "CONCEPCION", norm: "CONCEPCION" },
    ComunaMeta { region_idx: 10, name: "Contulmo", slug: "CONTULMO", norm: "CONTULMO" },
    ComunaMeta { region_idx: 10, name: "Coronel", slug: "CORONEL", norm: "CORONEL" },
    ComunaMeta { region_idx: 10, name: "Curanilahue", slug: "CURANILAHUE", norm: "CURANILAHUE" },
    ComunaMeta { region_idx: 10, name: "Florida", slug: "FLORIDA", norm: "FLORIDA" },
    ComunaMeta { region_idx: 10, name: "Hualpén", slug: "HUALPEN", norm: "HUALPEN" },
    ComunaMeta { region_idx: 10, name: "Hualqui", slug: "HUALQUI", norm: "HUALQUI" },
    ComunaMeta { region_idx: 10, name: "Laja", slug: "LAJA", norm: "LAJA" },
    ComunaMeta { region_idx: 10, name: "Lebu", slug: "LEBU", norm: "LEBU" },
    ComunaMeta { region_idx: 10, name: "Los Álamos", slug: "LOS_ALAMOS", norm: "LOS ALAMOS" },
    ComunaMeta { region_idx: 10, name: "Los Ángeles", slug: "LOS_ANGELES", norm: "LOS ANGELES" },
    ComunaMeta { region_idx: 10, name: "Lota", slug: "LOTA", norm: "LOTA" },
    ComunaMeta { region_idx: 10, name: "Mulchén", slug: "MULCHEN", norm: "MULCHEN" },
    ComunaMeta { region_idx: 10, name: "Nacimiento", slug: "NACIMIENTO", norm: "NACIMIENTO" },
    ComunaMeta { region_idx: 10, name: "Negrete", slug: "NEGRETE", norm: "NEGRETE" },
    ComunaMeta { region_idx: 10, name: "Penco", slug: "PENCO", norm: "PENCO" },
    ComunaMeta { region_idx: 10, name: "Quilaco", slug: "QUILACO", norm: "QUILACO" },
    ComunaMeta { region_idx: 10, name: "Quilleco", slug: "QUILLECO", norm: "QUILLECO" },
    ComunaMeta { region_idx: 10, name: "Santa Bárbara", slug: "SANTA_BARBARA", norm: "SANTA BARBARA" },
    ComunaMeta { region_idx: 10, name: "Santa Juana", slug: "SANTA_JUANA", norm: "SANTA JUANA" },
    ComunaMeta { region_idx: 10, name: "San Pedro de la Paz", slug: "SAN_PEDRO_DE_LA_PAZ", norm: "SAN PEDRO DE LA PAZ" },
    ComunaMeta { region_idx: 10, name: "San Rosendo", slug: "SAN_ROSENDO", norm: "SAN ROSENDO" },
    ComunaMeta { region_idx: 10, name: "Talcahuano", slug: "TALCAHUANO", norm: "TALCAHUANO" },
    ComunaMeta { region_idx: 10, name: "Tirúa", slug: "TIRUA", norm: "TIRUA" },
    ComunaMeta { region_idx: 10, name: "Tomé", slug: "TOME", norm: "TOME" },
    ComunaMeta { region_idx: 10, name: "Tucapel", slug: "TUCAPEL", norm: "TUCAPEL" },
    ComunaMeta { region_idx: 10, name: "Yumbel", slug: "YUMBEL", norm: "YUMBEL" },
    ComunaMeta { region_idx: 11, name: "Angol", slug: "ANGOL", norm: "ANGOL" },
    ComunaMeta { region_idx: 11, name: "Carahue", slug: "CARAHUE", norm: "CARAHUE" },
    ComunaMeta { region_idx: 11, name: "Cholchol", slug: "CHOLCHOL", norm: "CHOLCHOL" },
    ComunaMeta { region_idx: 11, name: "Collipulli", slug: "COLLIPULLI", norm: "COLLIPULLI" },
    ComunaMeta { region_idx: 11, name: "Cunco", slug: "CUNCO", norm: "CUNCO" },
    ComunaMeta { region_idx: 11, name: "Curacautín", slug: "CURACAUTIN", norm: "CURACAUTIN" },
    ComunaMeta { region_idx: 11, name: "Curarrehue", slug: "CURARREHUE", norm: "CURARREHUE" },
    ComunaMeta { region_idx: 11, name: "Ercilla", slug: "ERCILLA", norm: "ERCILLA" },
    ComunaMeta { region_idx: 11, name: "Freire", slug: "FREIRE", norm: "FREIRE" },
    ComunaMeta { region_idx: 11, name: "Galvarino", slug: "GALVARINO", norm: "GALVARINO" },
    ComunaMeta { region_idx: 11, name: "Gorbea", slug: "GORBEA", norm: "GORBEA" },
    ComunaMeta { region_idx: 11, name: "Lautaro", slug: "LAUTARO", norm: "LAUTARO" },
    ComunaMeta { region_idx: 11, name: "Loncoche", slug: "LONCOCHE", norm: "LONCOCHE" },
    ComunaMeta { region_idx: 11, name: "Lonquimay", slug: "LONQUIMAY", norm: "LONQUIMAY" },
    ComunaMeta { region_idx: 11, name: "Los Sauces", slug: "LOS_SAUCES", norm: "LOS SAUCES" },
    ComunaMeta { region_idx: 11, name: "Lumaco", slug: "LUMACO", norm: "LUMACO" },
    ComunaMeta { region_idx: 11, name: "Melipeuco", slug: "MELIPEUCO", norm: "MELIPEUCO" },
    ComunaMeta { region_idx: 11, name: "Nueva Imperial", slug: "NUEVA_IMPERIAL", norm: "NUEVA IMPERIAL" },
    ComunaMeta { region_idx: 11, name: "Padre Las Casas", slug: "PADRE_LAS_CASAS", norm: "PADRE LAS CASAS" },
    ComunaMeta { region_idx: 11, name: "Perquenco", slug: "PERQUENCO", norm: "PERQUENCO" },
    ComunaMeta { region_idx: 11, name: "Pitrufquén", slug: "PITRUFQUEN", norm: "PITRUFQUEN" },
    ComunaMeta { region_idx: 11, name: "Pucón", slug: "PUCON", norm: "PUCON" },
    ComunaMeta { region_idx: 11, name: "Purén", slug: "PUREN", norm: "PUREN" },
    ComunaMeta { region_idx: 11, name: "Renaico", slug: "RENAICO", norm: "RENAICO" },
    ComunaMeta { region_idx: 11, name: "Saavedra", slug: "SAAVEDRA", norm: "SAAVEDRA" },
    ComunaMeta { region_idx: 11, name: "Temuco", slug: "TEMUCO", norm: "TEMUCO" },
    ComunaMeta { region_idx: 11, name: "Teodoro Schmidt", slug: "TEODORO_SCHMIDT", norm: "TEODORO SCHMIDT" },
    ComunaMeta { region_idx: 11, name: "Toltén", slug: "TOLTEN", norm: "TOLTEN" },
    ComunaMeta { region_idx: 11, name: "Traiguén", slug: "TRAIGUEN", norm: "TRAIGUEN" },
    ComunaMeta { region_idx: 11, name: "Victoria", slug: "VICTORIA", norm: "VICTORIA" },
    ComunaMeta { region_idx: 11, name: "Vilcún", slug: "VILCUN", norm: "VILCUN" },
    ComunaMeta { region_idx: 11, name: "Villarrica", slug: "VILLARRICA", norm: "VILLARRICA" },
    ComunaMeta { region_idx: 12, name: "Corral", slug: "CORRAL", norm: "CORRAL" },
    ComunaMeta { region_idx: 12, name: "Futrono", slug: "FUTRONO", norm: "FUTRONO" },
    ComunaMeta { region_idx: 12, name: "Lago Ranco", slug: "LAGO_RANCO", norm: "LAGO RANCO" },
    ComunaMeta { region_idx: 12, name: "Lanco", slug: "LANCO", norm: "LANCO" },
    ComunaMeta { region_idx: 12, name: "La Unión", slug: "LA_UNION", norm: "LA UNION" },
    ComunaMeta { region_idx: 12, name: "Los Lagos", slug: "LOS_LAGOS", norm: "LOS LAGOS" },
    ComunaMeta { region_idx: 12, name: "Máfil", slug: "MAFIL", norm: "MAFIL" },
    ComunaMeta { region_idx: 12, name: "Mariquina", slug: "MARIQUINA", norm: "MARIQUINA" },
    ComunaMeta { region_idx: 12, name: "Paillaco", slug: "PAILLACO", norm: "PAILLACO" },
    ComunaMeta { region_idx: 12, name: "Panguipulli", slug: "PANGUIPULLI", norm: "PANGUIPULLI" },
    ComunaMeta { region_idx: 12, name: "Río Bueno", slug: "RIO_BUENO", norm: "RIO BUENO" },
    ComunaMeta { region_idx: 12, name: "Valdivia", slug: "VALDIVIA", norm: "VALDIVIA" },
    ComunaMeta { region_idx: 13, name: "Ancud", slug: "ANCUD", norm: "ANCUD" },
    ComunaMeta { region_idx: 13, name: "Calbuco", slug: "CALBUCO", norm: "CALBUCO" },
    ComunaMeta { region_idx: 13, name: "Castro", slug: "CASTRO", norm: "CASTRO" },
    ComunaMeta { region_idx: 13, name: "Chaitén", slug: "CHAITEN", norm: "CHAITEN" },
    ComunaMeta { region_idx: 13, name: "Chonchi", slug: "CHONCHI", norm: "CHONCHI" },
    ComunaMeta { region_idx: 13, name: "Cochamó", slug: "COCHAMO", norm: "COCHAMO" },
    ComunaMeta { region_idx: 13, name: "Curaco de Vélez", slug: "CURACO_DE_VELEZ", norm: "CURACO DE VELEZ" },
    ComunaMeta { region_idx: 13, name: "Dalcahue", slug: "DALCAHUE", norm: "DALCAHUE" },
    ComunaMeta { region_idx: 13, name: "Fresia", slug: "FRESIA", norm: "FRESIA" },
    ComunaMeta { region_idx: 13, name: "Frutillar", slug: "FRUTILLAR", norm: "FRUTILLAR" },
    ComunaMeta { region_idx: 13, name: "Futaleufú", slug: "FUTALEUFU", norm: "FUTALEUFU" },
    ComunaMeta { region_idx: 13, name: "Hualaihué", slug: "HUALAIHUE", norm: "HUALAIHUE" },
    ComunaMeta { region_idx: 13, name: "Llanquihue", slug: "LLANQUIHUE", norm: "LLANQUIHUE" },
    ComunaMeta { region_idx: 13, name: "Los Muermos", slug: "LOS_MUERMOS", norm: "LOS MUERMOS" },
    ComunaMeta { region_idx: 13, name: "Maullín", slug: "MAULLIN", norm: "MAULLIN" },
    ComunaMeta { region_idx: 13, name: "Osorno", slug: "OSORNO", norm: "OSORNO" },
    ComunaMeta { region_idx: 13, name: "Palena", slug: "PALENA", norm: "PALENA" },
    ComunaMeta { region_idx: 13, name: "Puerto Montt", slug: "PUERTO_MONTT", norm: "PUERTO MONTT" },
    ComunaMeta { region_idx: 13, name: "Puerto Octay", slug: "PUERTO_OCTAY", norm: "PUERTO OCTAY" },
    ComunaMeta { region_idx: 13, name: "Puerto Varas", slug: "PUERTO_VARAS", norm: "PUERTO VARAS" },
    ComunaMeta { region_idx: 13, name: "Puqueldón", slug: "PUQUELDON", norm: "PUQUELDON" },
    ComunaMeta { region_idx: 13, name: "Purranque", slug: "PURRANQUE", norm: "PURRANQUE" },
    ComunaMeta { region_idx: 13, name: "Puyehue", slug: "PUYEHUE", norm: "PUYEHUE" },
    ComunaMeta { region_idx: 13, name: "Queilén", slug: "QUEILEN", norm: "QUEILEN" },
    ComunaMeta { region_idx: 13, name: "Quellón", slug: "QUELLON", norm: "QUELLON" },
    ComunaMeta { region_idx: 13, name: "Quemchi", slug: "QUEMCHI", norm: "QUEMCHI" },
    ComunaMeta { region_idx: 13, name: "Quinchao", slug: "QUINCHAO", norm: "QUINCHAO" },
    ComunaMeta { region_idx: 13, name: "Río Negro", slug: "RIO_NEGRO", norm: "RIO NEGRO" },
    ComunaMeta { region_idx: 13, name: "San Juan de la Costa", slug: "SAN_JUAN_DE_LA_COSTA", norm: "SAN JUAN DE LA COSTA" },
    ComunaMeta { region_idx: 13, name: "San Pablo", slug: "SAN_PABLO", norm: "SAN PABLO" },
    ComunaMeta { region_idx: 14, name: "Aysén", slug: "AYSEN", norm: "AYSEN" },
    ComunaMeta { region_idx: 14, name: "Chile Chico", slug: "CHILE_CHICO", norm: "CHILE CHICO" },
    ComunaMeta { region_idx: 14, name: "Cisnes", slug: "CISNES", norm: "CISNES" },
    ComunaMeta { region_idx: 14, name: "Cochrane", slug: "COCHRANE", norm: "COCHRANE" },
    ComunaMeta { region_idx: 14, name: "Coyhaique", slug: "COYHAIQUE", norm: "COYHAIQUE" },
    ComunaMeta { region_idx: 14, name: "Guaitecas", slug: "GUAITECAS", norm: "GUAITECAS" },
    ComunaMeta { region_idx: 14, name: "Lago Verde", slug: "LAGO_VERDE", norm: "LAGO VERDE" },
    ComunaMeta { region_idx: 14, name: "O`Higgins", slug: "O_HIGGINS", norm: "O HIGGINS" },
    ComunaMeta { region_idx: 14, name: "Río Ibañez", slug: "RIO_IBANEZ", norm: "RIO IBANEZ" },
    ComunaMeta { region_idx: 14, name: "Tortel", slug: "TORTEL", norm: "TORTEL" },
    ComunaMeta { region_idx: 15, name: "Cabo de Hornos", slug: "CABO_DE_HORNOS", norm: "CABO DE HORNOS" },
    ComunaMeta { region_idx: 15, name: "Laguna Blanca", slug: "LAGUNA_BLANCA", norm: "LAGUNA BLANCA" },
    ComunaMeta { region_idx: 15, name: "Natales", slug: "NATALES", norm: "NATALES" },
    ComunaMeta { region_idx: 15, name: "Porvenir", slug: "PORVENIR", norm: "PORVENIR" },
    ComunaMeta { region_idx: 15, name: "Primavera", slug: "PRIMAVERA", norm: "PRIMAVERA" },
    ComunaMeta { region_idx: 15, name: "Punta Arenas", slug: "PUNTA_ARENAS", norm: "PUNTA ARENAS" },
    ComunaMeta { region_idx: 15, name: "Río Verde", slug: "RIO_VERDE", norm: "RIO VERDE" },
    ComunaMeta { region_idx: 15, name: "San Gregorio", slug: "SAN_GREGORIO", norm: "SAN GREGORIO" },
    ComunaMeta { region_idx: 15, name: "Timaukel", slug: "TIMAUKEL", norm: "TIMAUKEL" },
    ComunaMeta { region_idx: 15, name: "Torres del Paine", slug: "TORRES_DEL_PAINE", norm: "TORRES DEL PAINE" },
];

/// Normaliza texto a mayúsculas ASCII sin tildes ni signos (compatible con nombres SII y ArcGIS).
pub fn normalize_name(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_space = true;
    for ch in input.chars() {
        let mapped = match ch {
            'á' | 'Á' | 'à' | 'À' | 'ä' | 'Ä' | 'â' | 'Â' => 'A',
            'é' | 'É' | 'è' | 'È' | 'ë' | 'Ë' | 'ê' | 'Ê' => 'E',
            'í' | 'Í' | 'ì' | 'Ì' | 'ï' | 'Ï' | 'î' | 'Î' => 'I',
            'ó' | 'Ó' | 'ò' | 'Ò' | 'ö' | 'Ö' | 'ô' | 'Ô' => 'O',
            'ú' | 'Ú' | 'ù' | 'Ù' | 'ü' | 'Ü' | 'û' | 'Û' => 'U',
            'ñ' | 'Ñ' => 'N',
            'ç' | 'Ç' => 'C',
            c if c.is_ascii_alphanumeric() => c.to_ascii_uppercase(),
            _ => ' ',
        };
        if mapped == ' ' {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(mapped);
            last_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Resuelve la región (XV..XII) desde nombre normalizado y/o código numérico SII.
/// Importante: en el SII, 13xxx..16xxx corresponden a las 4 Direcciones Regionales de RM.
pub fn region_for_comuna(code: u32, name: &str) -> &'static RegionMeta {
    if !name.is_empty() {
        let nk = normalize_name(name);
        let mut found: Option<u8> = None;
        let mut unique = true;
        for cm in COMUNAS {
            if cm.norm == nk {
                if let Some(prev) = found {
                    if prev != cm.region_idx {
                        unique = false;
                        break;
                    }
                } else {
                    found = Some(cm.region_idx);
                }
            }
        }
        if unique {
            if let Some(ri) = found {
                return &REGIONS[ri as usize];
            }
        }
    }
    let idx = match code {
        1101 | 1106 | 1301 | 1302 => 0,     // XV Arica y Parinacota
        1000..=1999 => 1,                   // I Tarapacá
        2000..=2999 => 2,                   // II Antofagasta
        3000..=3999 => 3,                   // III Atacama
        4000..=4999 => 4,                   // IV Coquimbo
        5000..=5999 => 5,                   // V Valparaíso
        6000..=6999 => 7,                   // VI O'Higgins
        7000..=7999 => 8,                   // VII Maule
        8400..=8499 => 9,                   // XVI Ñuble
        8000..=8999 => 10,                  // VIII Biobío
        9000..=9999 => 11,                  // IX La Araucanía
        10100..=10199 => 12,                // XIV Los Ríos
        10000..=10999 => 13,                // X Los Lagos
        11000..=11999 => 14,                // XI Aysén
        12000..=12999 => 15,                // XII Magallanes
        13000..=16999 => 6,                 // RM Metropolitana (4 DR del SII)
        _ => 6,
    };
    &REGIONS[idx]
}

#[allow(dead_code)]
pub fn region_by_roman(roman: &str) -> Option<&'static RegionMeta> {
    let up = roman.trim().to_ascii_uppercase();
    REGIONS.iter().find(|r| r.roman == up)
}

pub fn arcgis_region_tokens(region_roman: &str) -> &'static [&'static str] {
    match region_roman {
        "XV" => &["ARICA", "PARINACOTA"],
        "I" => &["TARAPACA"],
        "II" => &["ANTOFAGASTA"],
        "III" => &["ATACAMA"],
        "IV" => &["COQUIMBO"],
        "V" => &["VALPARAISO"],
        "RM" => &["METROPOLITANA", "RM_NORTE", "RM_SUR"],
        "VI" => &["HIGGINS", "OHIGGINS"],
        "VII" => &["MAULE"],
        "XVI" => &["NUBLE"],
        "VIII" => &["BIOBIO"],
        "IX" => &["ARAUCANIA"],
        "XIV" => &["LOS RIOS", "LOS_RIOS"],
        "X" => &["LOS LAGOS", "LOS_LAGOS"],
        "XI" => &["AYSEN"],
        "XII" => &["MAGALLANES"],
        _ => &[],
    }
}

/// Convierte coordenadas UTM (hemisferio sur, elipsoide WGS84) a (lon, lat) grados.
pub fn utm_south_to_lonlat(easting: f64, northing: f64, zone: u32) -> (f64, f64) {
    const A: f64 = 6_378_137.0;
    const F: f64 = 1.0 / 298.257_223_563;
    const E2: f64 = 2.0 * F - F * F;
    const E4: f64 = E2 * E2;
    const E6: f64 = E4 * E2;
    const EP2: f64 = E2 / (1.0 - E2);
    const K0: f64 = 0.9996;
    const E0: f64 = 500_000.0;
    const N0: f64 = 10_000_000.0;

    let lon0 = ((zone as f64) * 6.0 - 183.0).to_radians();
    let e1 = (1.0 - (1.0 - E2).sqrt()) / (1.0 + (1.0 - E2).sqrt());
    let m_factor = A * (1.0 - E2 / 4.0 - 3.0 * E4 / 64.0 - 5.0 * E6 / 256.0);
    let mu_c1 = 1.5 * e1 - 27.0 * e1.powi(3) / 32.0;
    let mu_c2 = 21.0 * e1.powi(2) / 16.0 - 55.0 * e1.powi(4) / 32.0;
    let mu_c3 = 151.0 * e1.powi(3) / 96.0;
    let mu_c4 = 1097.0 * e1.powi(4) / 512.0;

    let x = easting - E0;
    let y = northing - N0;
    let m = y / K0;
    let mu = m / m_factor;
    let phi1 = mu
        + mu_c1 * (2.0 * mu).sin()
        + mu_c2 * (4.0 * mu).sin()
        + mu_c3 * (6.0 * mu).sin()
        + mu_c4 * (8.0 * mu).sin();

    let sin_p = phi1.sin();
    let cos_p = phi1.cos();
    let tan_p = phi1.tan();
    let denom = 1.0 - E2 * sin_p * sin_p;
    let n1 = A / denom.sqrt();
    let r1 = A * (1.0 - E2) / (denom * denom.sqrt());
    let t1 = tan_p * tan_p;
    let c1 = EP2 * cos_p * cos_p;
    let d = x / (n1 * K0);
    let d2 = d * d;
    let d3 = d2 * d;
    let d4 = d2 * d2;
    let d5 = d4 * d;
    let d6 = d4 * d2;

    let lat = phi1
        - (n1 * tan_p / r1)
            * (d2 / 2.0
                - (5.0 + 3.0 * t1 + 10.0 * c1 - 4.0 * c1 * c1 - 9.0 * EP2) * d4 / 24.0
                + (61.0 + 90.0 * t1 + 298.0 * c1 + 45.0 * t1 * t1 - 252.0 * EP2 - 3.0 * c1 * c1)
                    * d6
                    / 720.0);
    let lon = lon0
        + (d - (1.0 + 2.0 * t1 + c1) * d3 / 6.0
            + (5.0 - 2.0 * c1 + 28.0 * t1 - 3.0 * c1 * c1 + 8.0 * EP2 + 24.0 * t1 * t1)
                * d5
                / 120.0)
            / cos_p;

    (lon.to_degrees(), lat.to_degrees())
}

/// Convierte coordenadas desde cualquier SRS soportado en Chile a (lon, lat) WGS84.
pub fn source_to_lonlat(x: f64, y: f64, srs_id: i32) -> Result<(f64, f64), String> {
    match srs_id {
        4326 => Ok((x, y)),
        3857 => {
            let lon = (x / 6_378_137.0).to_degrees();
            let lat = (2.0 * (y / 6_378_137.0).exp().atan() - FRAC_PI_2).to_degrees();
            Ok((lon, lat))
        }
        32719 | 24879 => Ok(utm_south_to_lonlat(x, y, 19)),
        32718 | 24878 => Ok(utm_south_to_lonlat(x, y, 18)),
        32717 => Ok(utm_south_to_lonlat(x, y, 17)),
        32712 => Ok(utm_south_to_lonlat(x, y, 12)),
        other => Err(format!("CRS no soportado: EPSG:{other}")),
    }
}

#[inline]
pub fn lonlat_to_mercator(lon_deg: f64, lat_deg: f64) -> (f64, f64) {
    const R: f64 = 6_378_137.0;
    let lat_c = lat_deg.clamp(-85.05112878, 85.05112878);
    let mx = R * lon_deg.to_radians();
    let my = R * (FRAC_PI_4 + lat_c.to_radians() * 0.5).tan().ln();
    (mx, my)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_covers_16_regions() {
        assert_eq!(REGIONS.len(), 16);
        assert!(COMUNAS.len() >= 345);
    }

    #[test]
    fn sii_region_codes_handle_rm_and_new_regions() {
        assert_eq!(region_for_comuna(13101, "SANTIAGO").roman, "RM");
        assert_eq!(region_for_comuna(15108, "").roman, "RM");
        assert_eq!(region_for_comuna(16106, "").roman, "RM");
        assert_eq!(region_for_comuna(8401, "CHILLAN").roman, "XVI");
        assert_eq!(region_for_comuna(1101, "ARICA").roman, "XV");
        assert_eq!(region_for_comuna(1201, "IQUIQUE").roman, "I");
        assert_eq!(region_for_comuna(10101, "VALDIVIA").roman, "XIV");
        assert_eq!(region_for_comuna(7301, "LINARES").roman, "VII");
    }

    #[test]
    fn utm_zones_19s_18s_12s_project_accurately() {
        // Linares (~ -71.59, -35.85) in UTM 19S
        let (lon, lat) = utm_south_to_lonlat(266_000.0, 6_030_000.0, 19);
        assert!((lon - -71.59).abs() < 0.05 && (lat - -35.85).abs() < 0.05);
        // Puerto Montt (~ -72.94, -41.47) in UTM 18S
        let (lon18, lat18) = utm_south_to_lonlat(672_000.0, 5_407_000.0, 18);
        assert!((lon18 - -72.94).abs() < 0.05 && (lat18 - -41.47).abs() < 0.05);
        // Hanga Roa Rapa Nui (~ -109.42, -27.15) in UTM 12S
        let (lon12, lat12) = utm_south_to_lonlat(656_000.0, 6_996_000.0, 12);
        assert!((lon12 - -109.42).abs() < 0.05 && (lat12 - -27.15).abs() < 0.05);
    }
}
