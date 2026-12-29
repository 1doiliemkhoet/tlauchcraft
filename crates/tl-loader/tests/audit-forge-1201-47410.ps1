#requires -Version 5.1
[CmdletBinding()]
param()
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$version = '1.20.1-47.4.10'
$file = "forge-$version-installer.jar"
$url = "https://maven.minecraftforge.net/net/minecraftforge/forge/$version/$file"
$expectedInstallerSha1 = '66bfea9963bfa60d88bab6b2750e74a958392715'
$temp = Join-Path ([IO.Path]::GetTempPath()) ("tl-forge-audit-" + [guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($temp)
$jar = Join-Path $temp $file
$zip = $null
try {
    Write-Host "SOURCE_URL=$url"
    Invoke-WebRequest -Uri $url -OutFile $jar -UseBasicParsing
    $installerSha1 = (Get-FileHash -LiteralPath $jar -Algorithm SHA1).Hash.ToLowerInvariant()
    if ($installerSha1 -cne $expectedInstallerSha1) {
        throw "Official Forge installer SHA-1 mismatch: $installerSha1"
    }
    Add-Type -AssemblyName System.IO.Compression
    $zip = [IO.Compression.ZipFile]::OpenRead($jar)
    function Read-ZipText([string]$name) {
        $entry = $zip.GetEntry($name)
        if ($null -eq $entry) { throw "Missing official installer entry: $name" }
        $stream = $entry.Open()
        try {
            $reader = New-Object IO.StreamReader($stream, (New-Object Text.UTF8Encoding($false)), $true)
            try { return $reader.ReadToEnd() } finally { $reader.Dispose() }
        } finally { $stream.Dispose() }
    }
    $profileText = Read-ZipText 'install_profile.json'
    $profile = $profileText | ConvertFrom-Json
    if ($profile.minecraft -ne '1.20.1' -or $profile.version -ne '1.20.1-forge-47.4.10') {
        throw 'Installer profile identity mismatch'
    }
    $versionEntry = ([string]$profile.json).TrimStart('/')
    if ([string]::IsNullOrWhiteSpace($versionEntry)) { $versionEntry = 'version.json' }
    $versionText = Read-ZipText $versionEntry
    $derived = $versionText | ConvertFrom-Json
    if ($derived.id -ne '1.20.1-forge-47.4.10' -or
        $derived.inheritsFrom -ne '1.20.1' -or
        $derived.mainClass -ne 'cpw.mods.bootstraplauncher.BootstrapLauncher' -or
        [int]$derived.javaVersion.majorVersion -ne 17) {
        throw 'Derived version identity, Java major, or main class mismatch'
    }
    $profilePath = Join-Path $temp 'install_profile.json'
    $versionPath = Join-Path $temp 'version.json'
    [IO.File]::WriteAllText($profilePath, $profileText, (New-Object Text.UTF8Encoding($false)))
    [IO.File]::WriteAllText($versionPath, $versionText, (New-Object Text.UTF8Encoding($false)))
    $profileSha1 = (Get-FileHash -LiteralPath $profilePath -Algorithm SHA1).Hash.ToLowerInvariant()
    $versionRawSha1 = (Get-FileHash -LiteralPath $versionPath -Algorithm SHA1).Hash.ToLowerInvariant()
    $canonicalScript = 'import json,sys,hashlib; b=json.dumps(json.load(open(sys.argv[1],encoding="utf-8")),sort_keys=True,separators=(",",":"),ensure_ascii=False).encode("utf-8"); print(hashlib.sha1(b).hexdigest())'
    $versionCanonicalSha1 = (& python -c $canonicalScript $versionPath | Select-Object -Last 1).Trim()
    if ($LASTEXITCODE -ne 0 -or $versionCanonicalSha1 -notmatch '^[0-9a-f]{40}$') {
        throw 'Unable to calculate canonical version.json SHA-1 with Python'
    }
    $processors = @($profile.processors | Where-Object {
        $null -eq $_.sides -or @($_.sides).Count -eq 0 -or @($_.sides) -contains 'client'
    } | ForEach-Object {
        [ordered]@{
            jar = [string]$_.jar
            sides = @($_.sides)
            classpath = @($_.classpath)
            args = @($_.args)
            outputs = $_.outputs
        }
    })
    $profileLibraries = @($profile.libraries | ForEach-Object {
        [ordered]@{ name=$_.name; url=$_.url; sha1=$_.checksums[0]; size=$_.size }
    })
    $derivedLibraries = @($derived.libraries | ForEach-Object {
        [ordered]@{ name=$_.name; url=$_.url; sha1=$_.downloads.artifact.sha1; size=$_.downloads.artifact.size; path=$_.downloads.artifact.path }
    })
    $data = [ordered]@{}
    foreach ($key in $profile.data.PSObject.Properties.Name) {
        $entry = $profile.data.$key
        $data[$key] = [ordered]@{ client=$entry.client; server=$entry.server }
    }
    $report = [ordered]@{
        source_url = $url
        installer_bytes = (Get-Item -LiteralPath $jar).Length
        installer_sha1 = $installerSha1
        install_profile_entry = 'install_profile.json'
        profile_sha1 = $profileSha1
        version_entry = $versionEntry
        version_raw_sha1 = $versionRawSha1
        version_canonical_sha1 = $versionCanonicalSha1
        minecraft = $profile.minecraft
        forge = '47.4.10'
        java_major = [int]$derived.javaVersion.majorVersion
        main_class = [string]$derived.mainClass
        processor_count = $processors.Count
        processors = $processors
        profile_library_count = $profileLibraries.Count
        profile_libraries = $profileLibraries
        derived_library_count = $derivedLibraries.Count
        derived_libraries = $derivedLibraries
        profile_data = $data
        installer_profile_base64 = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($profileText))
        version_json_base64 = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($versionText))
    }
    $report | ConvertTo-Json -Depth 100 -Compress | Write-Output
    Write-Host 'FORGE_1201_47410_OFFICIAL_INSTALLER_AUDIT_PASS'
} finally {
    if ($null -ne $zip) { $zip.Dispose() }
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
}
