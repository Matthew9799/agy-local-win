fn main() {
    #[cfg(target_os = "windows")]
    {
        if std::path::Path::new("static/app.ico").is_file() {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("static/app.ico");
            res.set("ProductName", "Antigravity Local");
            res.set("FileDescription", "Antigravity Local Desktop AI Workspace (llama.cpp)");
            res.compile().expect("compile Windows resource icon");
        }
    }
}
