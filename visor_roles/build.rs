fn main() {
    #[cfg(windows)]
    {
        let ico = std::path::Path::new("assets/visor_roles.ico");
        if ico.exists() {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("assets/visor_roles.ico");
            res.set("ProductName", "Visor de Roles Prediales (SII Chile)");
            res.set("FileDescription", "Visor nacional de roles prediales, catastro SII y entorno territorial");
            res.set("FileVersion", "3.0.0.0");
            res.set("ProductVersion", "3.0.0.0");
            let _ = res.compile();
        }
    }
}

