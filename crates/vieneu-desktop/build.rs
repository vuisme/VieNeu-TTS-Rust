fn main() {
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        let icon = std::path::Path::new("assets/icon.ico");
        if icon.is_file() {
            res.set_icon("assets/icon.ico");
        }
        res.set("ProductName", "VieNeu TTS Rust");
        res.set("FileDescription", "VieNeu TTS Rust");
        res.set("CompanyName", "VieNeu");
        if let Err(err) = res.compile() {
            println!("cargo:warning=Could not embed Windows icon/version resource: {err}");
        }

        if std::env::var_os("CARGO_FEATURE_CUDA").is_some() {
            println!("cargo:rustc-link-lib=delayimp");
            for dll in [
                "nvcuda.dll",
                "cublas64_12.dll",
                "cublasLt64_12.dll",
                "curand64_10.dll",
                "nvrtc64_120_0.dll",
            ] {
                println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");
            }
        }
    }
}
