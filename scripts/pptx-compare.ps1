# Compares our renderer with PowerPoint (or LibreOffice) page by page for every
# PPTX in a folder.
#
#   powershell -File scripts/pptx-compare.ps1 -Samples <dir> -Work <dir>
#   powershell -File scripts/pptx-compare.ps1 -Reference libreoffice   # fallback
#
# For each deck it renders our pages, exports the same slides with PowerPoint COM
# (or converts to PDF with LibreOffice and renders that with our own reader), and
# diffs the two sets with `png_diff`. The summary is sorted by mean absolute
# error, so the decks that differ most come first.
param(
    [string]$Samples = "D:\OFDBox-Workspace\样例库\pptx",
    [string]$Work = "D:\OFDBox-Workspace\.pptx-compare",
    [double]$Dpi = 96,
    [string]$Reference = "office",
    [string]$Soffice = "C:\Program Files\LibreOffice\program\soffice.exe",
    [int]$Limit = 0
)

# Native tools write to stderr; do not turn those lines into terminating errors.
$ErrorActionPreference = "Continue"
$repo = Split-Path -Parent $PSScriptRoot
Write-Host "building the comparison tools..."
& cargo build --manifest-path (Join-Path $repo "Cargo.toml") -p ofdbox-folio --example document_to_png --example png_diff 2>&1 | Out-Null
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

$render = Join-Path $repo "target\debug\examples\document_to_png.exe"
$diff = Join-Path $repo "target\debug\examples\png_diff.exe"
$loProfile = Join-Path $Work "lo-profile"
foreach ($sub in "ours", "theirs", "pdf", "logs") {
    New-Item -ItemType Directory -Force (Join-Path $Work $sub) | Out-Null
}
New-Item -ItemType Directory -Force $loProfile | Out-Null

$decks = Get-ChildItem $Samples -Recurse -Filter *.pptx | Sort-Object Name
if ($Limit -gt 0) { $decks = $decks | Select-Object -First $Limit }

# PowerPoint must be driven from one process for the whole run.
$powerpoint = $null
if ($Reference -eq "office") {
    $powerpoint = New-Object -ComObject PowerPoint.Application
    try { $powerpoint.DisplayAlerts = 1 } catch { }
}

function Export-WithPowerPoint($deck, $outDir, $log) {
    $pres = $null
    try {
        # ReadOnly = -1, Untitled = 0, WithWindow = 0
        $pres = $powerpoint.Presentations.Open($deck, -1, 0, 0)
        $width = 1600.0
        $height = [math]::Round($width * $pres.PageSetup.SlideHeight / $pres.PageSetup.SlideWidth)
        $index = 1
        foreach ($slide in $pres.Slides) {
            $file = Join-Path $outDir ("page-{0:d3}.png" -f $index)
            $slide.Export($file, "PNG", [int]$width, [int]$height)
            $index++
        }
        $index - 1
    } catch {
        "PowerPoint export failed: $($_.Exception.Message)" | Out-File -Append -FilePath $log
        -1
    } finally {
        if ($pres -ne $null) {
            try { $pres.Close() } catch { }
            [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($pres)
        }
    }
}

$rows = @()
foreach ($deck in $decks) {
    $id = $deck.BaseName
    $ours = Join-Path $Work "ours\$id"
    $theirs = Join-Path $Work "theirs\$id"
    New-Item -ItemType Directory -Force $ours, $theirs | Out-Null
    $log = Join-Path $Work "logs\$id.log"
    "=== $($deck.Name) ===" | Set-Content $log

    $status = "ok"
    & $render $deck.FullName (Join-Path $ours "page") $Dpi 2>&1 | Out-File -Append -FilePath $log
    if ($LASTEXITCODE -ne 0) { $status = "our render failed" }

    if ($status -eq "ok") {
        if ($Reference -eq "office") {
            $count = Export-WithPowerPoint $deck.FullName $theirs $log
            if ($count -lt 0) { $status = "PowerPoint failed" }
        } else {
            $pdf = Join-Path $Work "pdf\$id.pdf"
            if (Test-Path $pdf) { Remove-Item $pdf }
            & $Soffice --headless "-env:UserInstallation=file:///$($loProfile -replace '\\','/')" --convert-to pdf --outdir (Join-Path $Work "pdf") $deck.FullName 2>&1 | Out-File -Append -FilePath $log
            if (-not (Test-Path $pdf)) { $status = "soffice failed" }
            if ($status -eq "ok") {
                & $render $pdf (Join-Path $theirs "page") $Dpi 2>&1 | Out-File -Append -FilePath $log
                if ($LASTEXITCODE -ne 0) { $status = "reference render failed" }
            }
        }
    }
    if ($status -ne "ok") {
        $rows += [pscustomobject]@{ File = $id; Pages = "-"; MeanMae = 999; MaxMae = 999; Status = $status }
        Write-Host "$id : $status"
        continue
    }

    $table = & $diff $ours $theirs 600
    $table | Set-Content (Join-Path $Work "logs\$id.diff.tsv")
    $pages = @($table | Where-Object { $_ -match "^\d+\t" })
    $ms = @()
    foreach ($line in $pages) {
        $parts = $line -split "`t"
        if ($parts[1] -ne "missing") { $ms += [double]$parts[1] }
    }
    $oursCount = (Get-ChildItem $ours -Filter *.png | Measure-Object).Count
    $theirsCount = (Get-ChildItem $theirs -Filter *.png | Measure-Object).Count
    if ($ms.Count -eq 0) {
        $rows += [pscustomobject]@{ File = $id; Pages = "$oursCount/$theirsCount"; MeanMae = 999; MaxMae = 999; Status = "no comparable page" }
    } else {
        $mean = ($ms | Measure-Object -Average).Average
        $max = ($ms | Measure-Object -Maximum).Maximum
        $rows += [pscustomobject]@{
            File = $id; Pages = "$oursCount/$theirsCount"
            MeanMae = [math]::Round($mean, 2); MaxMae = [math]::Round($max, 2); Status = "ok"
        }
    }
    Write-Host ("{0}: pages {1}/{2} mean mae {3}" -f $id, $oursCount, $theirsCount, $rows[-1].MeanMae)
}

if ($powerpoint -ne $null) {
    try { $powerpoint.Quit() } catch { }
    [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($powerpoint)
}

Write-Host ""
$rows = $rows | Sort-Object MeanMae -Descending
$rows | Format-Table -AutoSize
$rows | Export-Csv (Join-Path $Work "summary.csv") -NoTypeInformation
