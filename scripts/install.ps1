# Installs Breacher on Windows from its GitHub release (D-187):
#   irm https://github.com/Sahildhillon0/breacher-harness/releases/latest/download/install.ps1 | iex
# Downloads the x64 zip, checks it against the release's SHA256SUMS, puts breacher.exe (and the
# container's static daemon) in %LOCALAPPDATA%\Programs\breacher, or $env:BREACHER_INSTALL_DIR, and adds
# that folder to your user PATH. $env:BREACHER_VERSION picks a release (e.g. 0.1.0); the latest by
# default. $env:BREACHER_RELEASES_URL replaces https://github.com/Sahildhillon0/breacher-harness/releases
# (a mirror, or a test server; it then needs BREACHER_VERSION). $env:BREACHER_NO_MODIFY_PATH = 1 leaves
# PATH alone. No administrator rights are needed.
#
# All in one script block: `irm | iex` runs a script in the caller's scope, and nothing here
# (the error preference, the variables) should stay set in the user's shell afterwards.
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'

    $repo = 'Sahildhillon0/breacher-harness'
    $dir = if ($env:BREACHER_INSTALL_DIR) { $env:BREACHER_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\breacher' }

    function Say($text) { Write-Host "breacher: $text" }

    if (-not [Environment]::Is64BitOperatingSystem) { throw 'breacher: there is only an x64 build' }
    $target = 'x86_64-pc-windows-msvc'

    if ($env:BREACHER_VERSION) {
        $version = $env:BREACHER_VERSION.TrimStart('v')
    } else {
        $latest = Invoke-RestMethod "https://api.github.com/repos/$repo/releases/latest"
        $version = $latest.tag_name.TrimStart('v')
    }

    $name = "breacher-$version-$target"
    $releases = if ($env:BREACHER_RELEASES_URL) { $env:BREACHER_RELEASES_URL } else { "https://github.com/$repo/releases" }
    $base = "$releases/download/v$version"
    $work = Join-Path ([IO.Path]::GetTempPath()) ("breacher-install-" + [Guid]::NewGuid())
    New-Item -ItemType Directory -Force $work | Out-Null
    try {
        Say "downloading $name"
        Invoke-WebRequest "$base/$name.zip" -OutFile (Join-Path $work "$name.zip")
        Invoke-WebRequest "$base/SHA256SUMS" -OutFile (Join-Path $work 'SHA256SUMS')

        $line = Get-Content (Join-Path $work 'SHA256SUMS') | Where-Object { ($_ -split '\s+')[1].TrimStart('*') -eq "$name.zip" } | Select-Object -First 1
        if (-not $line) { throw "breacher: SHA256SUMS has no line for $name.zip" }
        $want = ($line -split '\s+')[0]
        $got = (Get-FileHash (Join-Path $work "$name.zip") -Algorithm SHA256).Hash
        if ($want -ne $got.ToLower()) { throw "breacher: the download's checksum doesn't match SHA256SUMS: not installing it" }

        Expand-Archive (Join-Path $work "$name.zip") -DestinationPath $work -Force
        New-Item -ItemType Directory -Force $dir | Out-Null
        foreach ($file in 'breacher.exe', 'breacher-sandboxd-static') {
            $from = Join-Path $work "$name\$file"
            if (Test-Path $from) {
                Copy-Item $from (Join-Path $dir $file) -Force
                Unblock-File (Join-Path $dir $file)
            }
        }
    } finally {
        Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
    }
    Say "installed breacher $version in $dir"

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $parts = if ($userPath) { $userPath -split ';' } else { @() }
    if ($env:BREACHER_NO_MODIFY_PATH) {
        if ($parts -notcontains $dir) { Say "$dir isn't on your PATH: add it to run breacher from anywhere" }
    } elseif ($parts -notcontains $dir) {
        [Environment]::SetEnvironmentVariable('Path', (($parts + $dir) -join ';').Trim(';'), 'User')
        $env:Path = "$env:Path;$dir"
        Say "added $dir to your PATH (new terminals see it)"
    }
    Say "run 'breacher doctor' to check the setup, then 'breacher' in a project folder"
}
