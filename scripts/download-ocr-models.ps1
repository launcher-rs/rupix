# Rupix OCR model downloader: fetches the RustO! PP-OCRv6 tiny trio.
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File scripts/download-ocr-models.ps1
#   powershell -ExecutionPolicy Bypass -File scripts/download-ocr-models.ps1 -Target Dev
#   powershell -ExecutionPolicy Bypass -File scripts/download-ocr-models.ps1 -Target Bundled
#   powershell -ExecutionPolicy Bypass -File scripts/download-ocr-models.ps1 -Source HF
#
# Sources (both carry the same ppocrv6-tiny trio, pick whichever is reachable):
#   Mirror      https://hf-mirror.com/byrizki/rusto-models/tree/main/ppocrv6-tiny
#   HF          https://huggingface.co/byrizki/rusto-models/tree/main/ppocrv6-tiny
#   -Source Auto (default) tries the domestic mirror first, then falls back to HuggingFace.
#
# The trio is ~6.4MB. After download, `cargo run` works (external mode);
# release bundles use `cargo run --features bundled-ocr-models`.
param(
    [ValidateSet("All", "Dev", "Bundled")]
    [string]$Target = "All",
    [ValidateSet("Auto", "Mirror", "HF")]
    [string]$Source = "Auto"
)

$ErrorActionPreference = "Stop"

# Model base URLs. hf-mirror 在国内更稳，作为首选；huggingface.co 作为回退。
# 注意远端按子目录存放 det.rten / rec.rten / dict.txt，落地时改成 rusto 的规范文件名。
$MirrorBase = "https://hf-mirror.com/byrizki/rusto-models/resolve/main/ppocrv6-tiny"
$HfBase = "https://huggingface.co/byrizki/rusto-models/resolve/main/ppocrv6-tiny"
$BaseUrls = switch ($Source) {
    "Mirror" { @($MirrorBase) }
    "HF" { @($HfBase) }
    default { @($MirrorBase, $HfBase) }
}

# 落地文件名（必须与 src/ocr.rs 中 DET_MODEL / REC_MODEL / KEYS_FILE 一致）与远端文件名。
$Files = @(
    @{ Local = "ppocrv6_tiny_det.rten"; Remote = "det.rten" },
    @{ Local = "ppocrv6_tiny_rec.rten"; Remote = "rec.rten" },
    @{ Local = "ppocrv6_dict.txt"; Remote = "dict.txt" }
)

# Repo root (the script lives in scripts/, its parent is the repo root).
$RepoRoot = Split-Path -Parent $PSScriptRoot
$DevDir = Join-Path $RepoRoot "temp/ocr-models"
$BundledDir = Join-Path $RepoRoot "assets/ocr-models"

if ($Target -eq "Dev") {
    $DestDirs = @($DevDir)
} elseif ($Target -eq "Bundled") {
    $DestDirs = @($BundledDir)
} else {
    $DestDirs = @($DevDir, $BundledDir)
}

foreach ($dir in $DestDirs) {
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    foreach ($item in $Files) {
        $dest = Join-Path $dir $item.Local
        if (Test-Path -LiteralPath $dest) {
            Write-Host "Exists, skip: $dest"
            continue
        }
        # 按源顺序逐个尝试：Auto 模式下镜像不通就自动换 HuggingFace。
        $downloaded = $false
        foreach ($base in $BaseUrls) {
            $url = "$base/$($item.Remote)"
            try {
                Write-Host "Downloading $url -> $dest"
                Invoke-WebRequest -Uri $url -OutFile $dest -UseBasicParsing
                $downloaded = $true
                break
            } catch {
                Write-Warning "Failed from $base : $($_.Exception.Message)"
                # 半截文件留着会让下一次「已存在」误判，直接删掉重来。
                if (Test-Path -LiteralPath $dest) { Remove-Item -LiteralPath $dest -Force }
            }
        }
        if (-not $downloaded) {
            throw "All sources failed for $($item.Local) (tried: $($BaseUrls -join ', '))"
        }
    }
}

Write-Host "Done. Verify the trio, then run cargo run (external) or cargo run --features bundled-ocr-models (bundled)."
