//! Resolución unificada de rutas de datos (modo portable/desarrollo vs instalación Windows `%LOCALAPPDATA%\VisorRoles`).

use std::fs;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct AppPaths {
    /// Carpeta base de datos del usuario (`roles.bin`, `catastro.bin`, `entorno_v2.bin`, `cambios_usuario.txt`).
    pub data_dir: PathBuf,
    /// Carpeta raíz de archivos de entrada (`sii_zips/`, `catastros/`, `entorno/`, `exports/`).
    #[allow(dead_code)]
    pub raw_root: PathBuf,
    pub sii_zips_dir: PathBuf,
    pub catastros_dir: PathBuf,
    pub entorno_dir: PathBuf,
    pub exports_dir: PathBuf,
    pub cache_tiles_dir: PathBuf,
    pub etl_cache_dir: PathBuf,
    #[allow(dead_code)]
    pub is_portable: bool,
}

impl AppPaths {
    pub fn resolve() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(PathBuf::from));
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

        // 1. Modo desarrollo: ejecutándose desde raíz del repo o visor_roles/target/release/
        let dev_candidates: Vec<(PathBuf, PathBuf)> = [
            // cwd == visor_roles/
            Some((cwd.join("data"), cwd.parent().map(|p| p.join("data")).unwrap_or_else(|| cwd.join("data")))),
            // cwd == repo root
            Some((cwd.join("visor_roles").join("data"), cwd.join("data"))),
            // exe == repo/visor_roles/target/release/visor_roles.exe
            exe_dir.as_ref().and_then(|d| {
                let vr = d.parent()?.parent()?;
                let root = vr.parent()?;
                if vr.join("Cargo.toml").exists() {
                    Some((vr.join("data"), root.join("data")))
                } else {
                    None
                }
            }),
        ]
        .into_iter()
        .flatten()
        .collect();

        for (data_dir, raw_root) in dev_candidates {
            if data_dir.join("active_comunas.json").exists()
                || data_dir.join("roles.bin").exists()
                || raw_root.join("sii_zips").exists()
                || data_dir.join("cambios_usuario.txt").exists()
            {
                return Self::from_roots(data_dir, raw_root, true);
            }
        }

        // 2. Modo portable: existe `data/` al lado del ejecutable (y no está en Program Files)
        if let Some(ref d) = exe_dir {
            let in_prog_files = d
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("program files");
            if !in_prog_files
                && (d.join("data").join("active_comunas.json").exists()
                    || d.join("data").join("roles.bin").exists()
                    || d.join("portable.flag").exists())
            {
                let data_dir = d.join("data");
                return Self::from_roots(data_dir.clone(), d.join("data_raw"), true);
            }
        }

        // 3. Modo instalado Windows: `%LOCALAPPDATA%\VisorRoles`
        if let Some(local_app) = std::env::var_os("LOCALAPPDATA") {
            let base = PathBuf::from(local_app).join("VisorRoles");
            return Self::from_roots(base.join("data"), base, false);
        }

        // 4. Fallback relativo
        let base = exe_dir.unwrap_or(cwd);
        Self::from_roots(base.join("data"), base.join("data_raw"), true)
    }

    fn from_roots(data_dir: PathBuf, raw_root: PathBuf, is_portable: bool) -> Self {
        let cache_tiles_dir = if is_portable {
            data_dir
                .parent()
                .map(|p| p.join("cache_tiles"))
                .unwrap_or_else(|| raw_root.join("cache_tiles"))
        } else {
            raw_root.join("cache_tiles")
        };
        let etl_cache_dir = raw_root.join("cache_etl");
        Self {
            sii_zips_dir: raw_root.join("sii_zips"),
            catastros_dir: raw_root.join("catastros"),
            entorno_dir: raw_root.join("entorno"),
            exports_dir: raw_root.join("exports"),
            data_dir,
            raw_root,
            cache_tiles_dir,
            etl_cache_dir,
            is_portable,
        }
    }

    pub fn ensure_dirs(&self) {
        let _ = fs::create_dir_all(&self.data_dir);
        let _ = fs::create_dir_all(self.comunas_dir());
        let _ = fs::create_dir_all(&self.sii_zips_dir);
        let _ = fs::create_dir_all(&self.catastros_dir);
        let _ = fs::create_dir_all(&self.entorno_dir);
        let _ = fs::create_dir_all(&self.exports_dir);
        let _ = fs::create_dir_all(&self.cache_tiles_dir);
        let _ = fs::create_dir_all(self.sii_parsed_cache_dir());
        let _ = fs::create_dir_all(self.catastro_slices_cache_dir());
        let _ = fs::create_dir_all(self.catastro_slices_v2_dir());
        let _ = fs::create_dir_all(self.entorno_http_cache_dir());
        let _ = fs::create_dir_all(self.empresas_sii_raw_dir());
        let _ = fs::create_dir_all(self.dem_cache_dir());
        let _ = fs::create_dir_all(self.avaluos_dir());
    }

    pub fn comunas_dir(&self) -> PathBuf {
        self.data_dir.join("comunas")
    }

    #[allow(dead_code)]
    pub fn comuna_dir(&self, key: &str) -> PathBuf {
        self.comunas_dir().join(key)
    }

    pub fn active_comunas_json(&self) -> PathBuf {
        self.data_dir.join("active_comunas.json")
    }

    pub fn bvh_cache_path(&self) -> PathBuf {
        self.comunas_dir().join(".bvh_cache.bin")
    }

    pub fn has_any_data(&self) -> bool {
        self.active_comunas_json().exists() || self.roles_bin().exists()
    }

    pub fn sii_parsed_cache_dir(&self) -> PathBuf {
        self.etl_cache_dir.join("sii_parsed")
    }

    pub fn catastro_slices_cache_dir(&self) -> PathBuf {
        self.etl_cache_dir.join("catastro_slices")
    }

    pub fn catastro_slices_v2_dir(&self) -> PathBuf {
        self.etl_cache_dir.join("catastro_slices_v2")
    }

    pub fn entorno_http_cache_dir(&self) -> PathBuf {
        self.etl_cache_dir.join("entorno_http")
    }

    pub fn clear_etl_cache(&self) -> Result<(), String> {
        if self.etl_cache_dir.exists() {
            fs::remove_dir_all(&self.etl_cache_dir)
                .map_err(|e| format!("No se pudo limpiar {}: {e}", self.etl_cache_dir.display()))?;
        }
        let _ = fs::create_dir_all(self.sii_parsed_cache_dir());
        let _ = fs::create_dir_all(self.catastro_slices_cache_dir());
        let _ = fs::create_dir_all(self.catastro_slices_v2_dir());
        let _ = fs::create_dir_all(self.entorno_http_cache_dir());
        Ok(())
    }

    pub fn roles_bin(&self) -> PathBuf {
        self.data_dir.join("roles.bin")
    }

    pub fn notas_bin(&self) -> PathBuf {
        self.data_dir.join("notas.bin")
    }

    pub fn catastro_bin(&self) -> PathBuf {
        self.data_dir.join("catastro.bin")
    }

    pub fn entorno_bin(&self) -> PathBuf {
        self.data_dir.join("entorno_v2.bin")
    }

    pub fn edits_file(&self) -> PathBuf {
        self.data_dir.join("cambios_usuario.txt")
    }

    #[allow(dead_code)]
    pub fn remates_csv(&self) -> PathBuf {
        self.entorno_dir.join("remates_tgr.csv")
    }

    pub fn empresas_db_path(&self) -> PathBuf {
        self.data_dir.join("portal_chile.db")
    }

    pub fn empresas_graph_cache_path(&self) -> PathBuf {
        self.data_dir.join("portal_chile_graph.bin")
    }

    pub fn empresas_sii_raw_dir(&self) -> PathBuf {
        self.raw_root.join("empresas_sii")
    }

    pub fn dem_cache_dir(&self) -> PathBuf {
        self.etl_cache_dir.join("dem_cog")
    }

    pub fn vicana_db_path(&self) -> PathBuf {
        self.data_dir.join("vicana_cache.db")
    }

    pub fn clima_bin_path(&self) -> PathBuf {
        self.data_dir.join("clima.bin")
    }

    pub fn suelos_http_cache_dir(&self) -> PathBuf {
        self.etl_cache_dir.join("suelos_http")
    }

    pub fn clima_tmp_cache_dir(&self) -> PathBuf {
        self.etl_cache_dir.join("clima_tmp")
    }

    pub fn avaluos_dir(&self) -> PathBuf {
        self.exports_dir.join("avaluos")
    }

    pub fn open_in_explorer(path: &std::path::Path) {
        let _ = fs::create_dir_all(path);
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("explorer").arg(path).spawn();
        }
    }

    pub fn open_url(url: &str) {
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("rundll32.exe")
                .args(["url.dll,FileProtocolHandler", url])
                .spawn();
        }
        #[cfg(not(windows))]
        {
            let _ = std::process::Command::new("xdg-open").arg(url).spawn();
        }
    }
}
