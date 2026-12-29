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
    function Read-ZipBytes([string]$name) {
        $entry = $zip.GetEntry($name)
        if ($null -eq $entry) { throw "Missing official installer entry: $name" }
        $stream = $entry.Open()
        try {
            $memory = New-Object IO.MemoryStream
            try { $stream.CopyTo($memory); return ,$memory.ToArray() } finally { $memory.Dispose() }
        } finally { $stream.Dispose() }
    }
    $profileBytes = Read-ZipBytes 'install_profile.json'
    $profileText = [Text.Encoding]::UTF8.GetString($profileBytes)
    $profile = $profileText | ConvertFrom-Json
    if ($profile.minecraft -ne '1.20.1' -or $profile.version -ne '1.20.1-forge-47.4.10') {
        throw 'Installer profile identity mismatch'
    }
    $versionEntry = ([string]$profile.json).TrimStart('/')
    if ([string]::IsNullOrWhiteSpace($versionEntry)) { $versionEntry = 'version.json' }
    $versionBytes = Read-ZipBytes $versionEntry
    $versionText = [Text.Encoding]::UTF8.GetString($versionBytes)
    $derived = $versionText | ConvertFrom-Json
    if ($derived.id -ne '1.20.1-forge-47.4.10' -or
        $derived.inheritsFrom -ne '1.20.1' -or
        $derived.mainClass -ne 'cpw.mods.bootstraplauncher.BootstrapLauncher') {
        throw 'Derived version identity or main class mismatch'
    }

    # Forge 1.20.1 version.json does not carry javaVersion. Derive Java policy
    # from the independently published Mojang 1.20.1 parent version metadata.
    $manifestPath = Join-Path $temp 'version_manifest_v2.json'
    Invoke-WebRequest -Uri 'https://piston-meta.mojang.com/mc/game/version_manifest_v2.json' -OutFile $manifestPath -UseBasicParsing
    $manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
    $parentEntry = @($manifest.versions | Where-Object { $_.id -eq '1.20.1' } | Select-Object -First 1)
    if ($parentEntry.Count -ne 1 -or [string]::IsNullOrWhiteSpace([string]$parentEntry[0].url)) {
        throw 'Official Mojang 1.20.1 version metadata URL missing'
    }
    $parentPath = Join-Path $temp 'mojang-1.20.1.json'
    Invoke-WebRequest -Uri ([string]$parentEntry[0].url) -OutFile $parentPath -UseBasicParsing
    $parent = Get-Content -LiteralPath $parentPath -Raw | ConvertFrom-Json
    if ($parent.id -ne '1.20.1' -or [int]$parent.javaVersion.majorVersion -ne 17) {
        throw 'Official Mojang parent does not require Java 17'
    }

    $profilePath = Join-Path $temp 'install_profile.json'
    $versionPath = Join-Path $temp 'version.json'
    [IO.File]::WriteAllBytes($profilePath, $profileBytes)
    [IO.File]::WriteAllBytes($versionPath, $versionBytes)
    $profileSha1 = (Get-FileHash -LiteralPath $profilePath -Algorithm SHA1).Hash.ToLowerInvariant()
    $versionRawSha1 = (Get-FileHash -LiteralPath $versionPath -Algorithm SHA1).Hash.ToLowerInvariant()
    $canonicalScript = 'import json,sys,hashlib; b=json.dumps(json.load(open(sys.argv[1],encoding="utf-8")),sort_keys=True,separators=(",",":"),ensure_ascii=False).encode("utf-8"); print(hashlib.sha1(b).hexdigest())'
    $versionCanonicalSha1 = (& python -c $canonicalScript $versionPath | Select-Object -Last 1).Trim()
    if ($LASTEXITCODE -ne 0 -or $versionCanonicalSha1 -notmatch '^[0-9a-f]{40}$') {
        throw 'Unable to calculate canonical version.json SHA-1 with Python'
    }
    if ($profileSha1 -cne '264c35035192059f9ca3313461c7dc5ef222380e' -or
        $versionRawSha1 -cne '7df0e0f336b41bda764f1e863b56872faee1caf8' -or
        $versionCanonicalSha1 -cne '5d364cc8a019074aaf84198e722187e784520790') {
        throw 'Official Forge 47.4.10 profile/version metadata fingerprint mismatch'
    }
    foreach ($raw in @($profile.processors)) {
        $sidesProperty = $raw.PSObject.Properties['sides']
        $sides = @()
        if ($null -ne $sidesProperty -and $null -ne $sidesProperty.Value) { $sides = @($sidesProperty.Value) }
        if ($sides.Count -gt 0 -and $sides -notcontains 'client') { continue }
        $classpathProperty = $raw.PSObject.Properties['classpath']
        $argsProperty = $raw.PSObject.Properties['args']
        $outputsProperty = $raw.PSObject.Properties['outputs']
        $classpath = if ($null -ne $classpathProperty) { @($classpathProperty.Value) } else { @() }
        $arguments = if ($null -ne $argsProperty) { @($argsProperty.Value) } else { @() }
        $processorOutputs = if ($null -ne $outputsProperty) { $outputsProperty.Value } else { $null }
        $processors += [ordered]@{
            jar = [string]$raw.jar
            sides = $sides
            classpath = $classpath
            args = $arguments
            outputs = $processorOutputs
        }
    }
    $expectedJars = @(
        'net.minecraftforge:installertools:1.4.1',
        'net.minecraftforge:installertools:1.4.1',
        'net.minecraftforge:installertools:1.4.1',
        'net.minecraftforge:jarsplitter:1.1.4',
        'net.minecraftforge:ForgeAutoRenamingTool:0.1.22:all',
        'net.minecraftforge:binarypatcher:1.1.1'
    )
    $actualJars = @($processors | ForEach-Object { [string]$_.jar })
    if ($actualJars.Count -ne 6 -or [string]::Join('|',$actualJars) -cne [string]::Join('|',$expectedJars)) {
        throw "Forge 47.4.10 client processor graph mismatch: $([string]::Join(' -> ',$actualJars))"
    }
    if ($profile.libraries.Count -ne 36 -or $derived.libraries.Count -ne 29) {
        throw 'Forge 47.4.10 library inventory count mismatch'
    }
    $patched = ([string]$profile.data.PATCHED_SHA.client).Trim("'")
    $slim = ([string]$profile.data.MC_SLIM_SHA.client).Trim("'")
    $extra = ([string]$profile.data.MC_EXTRA_SHA.client).Trim("'")
    if ($patched -cne '4d8a9a63dc16a45d7fc5c54c627234f601d0cc17' -or
        $slim -cne 'de86b035d2da0f78940796bb95c39a932ed84834' -or
        $extra -cne '8c5a95cbce940cfdb304376ae9fea47968d02587') {
        throw 'Forge 47.4.10 generated client output SHA-1 metadata mismatch'
    }
    $outputs = @()
    foreach ($processor in $processors) {
        if ($null -ne $processor.outputs) {
            foreach ($property in $processor.outputs.PSObject.Properties) {
                $outputs += [ordered]@{processor=$processor.jar;path=$property.Name;sha1=[string]$property.Value}
            }
        }
    }
    $profileLibraries = @($profile.libraries | ForEach-Object { [string]$_.name })
    $derivedLibraries = @($derived.libraries | ForEach-Object { [string]$_.name })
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
        mojang_parent_version_url = [string]$parentEntry[0].url
        mojang_parent_java_major = [int]$parent.javaVersion.majorVersion
        minecraft = $profile.minecraft
        forge = '47.4.10'
        java_major = 17
        main_class = [string]$derived.mainClass
        processor_count = $processors.Count
        processors = $processors
        processor_outputs = $outputs
        profile_library_count = $profileLibraries.Count
        profile_libraries = $profileLibraries
        derived_library_count = $derivedLibraries.Count
        derived_libraries = $derivedLibraries
        profile_data = $data
        installer_profile_base64 = [Convert]::ToBase64String($profileBytes)
        version_json_base64 = [Convert]::ToBase64String($versionBytes)
        mojang_parent_json_base64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes($parentPath))
    }
    $report | ConvertTo-Json -Depth 100 -Compress | Write-Output
    Write-Host 'FORGE_1201_47410_OFFICIAL_INSTALLER_AUDIT_PASS'
} finally {
    if ($null -ne $zip) { $zip.Dispose() }
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
}
) {
        throw 'Unable to calculate canonical version.json SHA-1 with Python'
    }

    if ($profileSha1 -cne '264c35035192059f9ca3313461c7dc5ef222380e' -or
        $versionRawSha1 -cne '7df0e0f336b41bda764f1e863b56872faee1caf8' -or
        $versionCanonicalSha1 -cne '5d364cc8a019074aaf84198e722187e784520790') {
        throw 'Official Forge 47.4.10 profile/version metadata fingerprint mismatch'
    }
    $processors = @()
    foreach ($raw in @($profile.processors)) {
        $sidesProperty = $raw.PSObject.Properties['sides']
        $sides = @()
        if ($null -ne $sidesProperty -and $null -ne $sidesProperty.Value) { $sides = @($sidesProperty.Value) }
        if ($sides.Count -gt 0 -and $sides -notcontains 'client') { continue }
        $classpathProperty = $raw.PSObject.Properties['classpath']
        $argsProperty = $raw.PSObject.Properties['args']
        $outputsProperty = $raw.PSObject.Properties['outputs']
        $classpath = if ($null -ne $classpathProperty) { @($classpathProperty.Value) } else { @() }
        $arguments = if ($null -ne $argsProperty) { @($argsProperty.Value) } else { @() }
        $processorOutputs = if ($null -ne $outputsProperty) { $outputsProperty.Value } else { $null }
        $processors += [ordered]@{
            jar = [string]$raw.jar
            sides = $sides
            classpath = $classpath
            args = $arguments
            outputs = $processorOutputs
        }
    }
    $outputs = @()
    foreach ($processor in $processors) {
        if ($null -ne $processor.outputs) {
            foreach ($property in $processor.outputs.PSObject.Properties) {
                $outputs += [ordered]@{processor=$processor.jar;path=$property.Name;sha1=[string]$property.Value}
            }
        }
    }
    $profileLibraries = @($profile.libraries | ForEach-Object { [string]$_.name })
    $derivedLibraries = @($derived.libraries | ForEach-Object { [string]$_.name })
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
        mojang_parent_version_url = [string]$parentEntry[0].url
        mojang_parent_java_major = [int]$parent.javaVersion.majorVersion
        minecraft = $profile.minecraft
        forge = '47.4.10'
        java_major = 17
        main_class = [string]$derived.mainClass
        processor_count = $processors.Count
        processors = $processors
        processor_outputs = $outputs
        profile_library_count = $profileLibraries.Count
        profile_libraries = $profileLibraries
        derived_library_count = $derivedLibraries.Count
        derived_libraries = $derivedLibraries
        profile_data = $data
        installer_profile_base64 = [Convert]::ToBase64String($profileBytes)
        version_json_base64 = [Convert]::ToBase64String($versionBytes)
        mojang_parent_json_base64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes($parentPath))
    }
    $report | ConvertTo-Json -Depth 100 -Compress | Write-Output
    Write-Host 'FORGE_1201_47410_OFFICIAL_INSTALLER_AUDIT_PASS'
} finally {
    if ($null -ne $zip) { $zip.Dispose() }
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
}
) {
        throw 'Unable to calculate canonical version.json SHA-1 with Python'
    }
    if ($profileSha1 -cne '264c35035192059f9ca3313461c7dc5ef222380e' -or
        $versionRawSha1 -cne '7df0e0f336b41bda764f1e863b56872faee1caf8' -or
        $versionCanonicalSha1 -cne '5d364cc8a019074aaf84198e722187e784520790') {
        throw 'Official Forge 47.4.10 profile/version metadata fingerprint mismatch'
    }
    $processors = @()
    foreach ($raw in @($profile.processors)) {
        $sidesProperty = $raw.PSObject.Properties['sides']
        $sides = @()
        if ($null -ne $sidesProperty -and $null -ne $sidesProperty.Value) { $sides = @($sidesProperty.Value) }
        if ($sides.Count -gt 0 -and $sides -notcontains 'client') { continue }
        $classpathProperty = $raw.PSObject.Properties['classpath']
        $argsProperty = $raw.PSObject.Properties['args']
        $outputsProperty = $raw.PSObject.Properties['outputs']
        $classpath = if ($null -ne $classpathProperty) { @($classpathProperty.Value) } else { @() }
        $arguments = if ($null -ne $argsProperty) { @($argsProperty.Value) } else { @() }
        $processorOutputs = if ($null -ne $outputsProperty) { $outputsProperty.Value } else { $null }
        $processors += [ordered]@{
            jar = [string]$raw.jar
            sides = $sides
            classpath = $classpath
            args = $arguments
            outputs = $processorOutputs
        }
    }
    $expectedJars = @(
        'net.minecraftforge:installertools:1.4.1',
        'net.minecraftforge:installertools:1.4.1',
        'net.minecraftforge:installertools:1.4.1',
        'net.minecraftforge:jarsplitter:1.1.4',
        'net.minecraftforge:ForgeAutoRenamingTool:0.1.22:all',
        'net.minecraftforge:binarypatcher:1.1.1'
    )
    $actualJars = @($processors | ForEach-Object { [string]$_.jar })
    if ($actualJars.Count -ne 6 -or [string]::Join('|',$actualJars) -cne [string]::Join('|',$expectedJars)) {
        throw "Forge 47.4.10 client processor graph mismatch: $([string]::Join(' -> ',$actualJars))"
    }
    if ($profile.libraries.Count -ne 36 -or $derived.libraries.Count -ne 29) {
        throw 'Forge 47.4.10 library inventory count mismatch'
    }
    $patched = ([string]$profile.data.PATCHED_SHA.client).Trim("'")
    $slim = ([string]$profile.data.MC_SLIM_SHA.client).Trim("'")
    $extra = ([string]$profile.data.MC_EXTRA_SHA.client).Trim("'")
    if ($patched -cne '4d8a9a63dc16a45d7fc5c54c627234f601d0cc17' -or
        $slim -cne 'de86b035d2da0f78940796bb95c39a932ed84834' -or
        $extra -cne '8c5a95cbce940cfdb304376ae9fea47968d02587') {
        throw 'Forge 47.4.10 generated client output SHA-1 metadata mismatch'
    }
    $outputs = @()
    foreach ($processor in $processors) {
        if ($null -ne $processor.outputs) {
            foreach ($property in $processor.outputs.PSObject.Properties) {
                $outputs += [ordered]@{processor=$processor.jar;path=$property.Name;sha1=[string]$property.Value}
            }
        }
    }
    $profileLibraries = @($profile.libraries | ForEach-Object { [string]$_.name })
    $derivedLibraries = @($derived.libraries | ForEach-Object { [string]$_.name })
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
        mojang_parent_version_url = [string]$parentEntry[0].url
        mojang_parent_java_major = [int]$parent.javaVersion.majorVersion
        minecraft = $profile.minecraft
        forge = '47.4.10'
        java_major = 17
        main_class = [string]$derived.mainClass
        processor_count = $processors.Count
        processors = $processors
        processor_outputs = $outputs
        profile_library_count = $profileLibraries.Count
        profile_libraries = $profileLibraries
        derived_library_count = $derivedLibraries.Count
        derived_libraries = $derivedLibraries
        profile_data = $data
        installer_profile_base64 = [Convert]::ToBase64String($profileBytes)
        version_json_base64 = [Convert]::ToBase64String($versionBytes)
        mojang_parent_json_base64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes($parentPath))
    }
    $report | ConvertTo-Json -Depth 100 -Compress | Write-Output
    Write-Host 'FORGE_1201_47410_OFFICIAL_INSTALLER_AUDIT_PASS'
} finally {
    if ($null -ne $zip) { $zip.Dispose() }
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
}
) {
        throw 'Unable to calculate canonical version.json SHA-1 with Python'
    }

    if ($profileSha1 -cne '264c35035192059f9ca3313461c7dc5ef222380e' -or
        $versionRawSha1 -cne '7df0e0f336b41bda764f1e863b56872faee1caf8' -or
        $versionCanonicalSha1 -cne '5d364cc8a019074aaf84198e722187e784520790') {
        throw 'Official Forge 47.4.10 profile/version metadata fingerprint mismatch'
    }
    $processors = @()
    foreach ($raw in @($profile.processors)) {
        $sidesProperty = $raw.PSObject.Properties['sides']
        $sides = @()
        if ($null -ne $sidesProperty -and $null -ne $sidesProperty.Value) { $sides = @($sidesProperty.Value) }
        if ($sides.Count -gt 0 -and $sides -notcontains 'client') { continue }
        $classpathProperty = $raw.PSObject.Properties['classpath']
        $argsProperty = $raw.PSObject.Properties['args']
        $outputsProperty = $raw.PSObject.Properties['outputs']
        $classpath = if ($null -ne $classpathProperty) { @($classpathProperty.Value) } else { @() }
        $arguments = if ($null -ne $argsProperty) { @($argsProperty.Value) } else { @() }
        $processorOutputs = if ($null -ne $outputsProperty) { $outputsProperty.Value } else { $null }
        $processors += [ordered]@{
            jar = [string]$raw.jar
            sides = $sides
            classpath = $classpath
            args = $arguments
            outputs = $processorOutputs
        }
    }
    $outputs = @()
    foreach ($processor in $processors) {
        if ($null -ne $processor.outputs) {
            foreach ($property in $processor.outputs.PSObject.Properties) {
                $outputs += [ordered]@{processor=$processor.jar;path=$property.Name;sha1=[string]$property.Value}
            }
        }
    }
    $profileLibraries = @($profile.libraries | ForEach-Object { [string]$_.name })
    $derivedLibraries = @($derived.libraries | ForEach-Object { [string]$_.name })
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
        mojang_parent_version_url = [string]$parentEntry[0].url
        mojang_parent_java_major = [int]$parent.javaVersion.majorVersion
        minecraft = $profile.minecraft
        forge = '47.4.10'
        java_major = 17
        main_class = [string]$derived.mainClass
        processor_count = $processors.Count
        processors = $processors
        processor_outputs = $outputs
        profile_library_count = $profileLibraries.Count
        profile_libraries = $profileLibraries
        derived_library_count = $derivedLibraries.Count
        derived_libraries = $derivedLibraries
        profile_data = $data
        installer_profile_base64 = [Convert]::ToBase64String($profileBytes)
        version_json_base64 = [Convert]::ToBase64String($versionBytes)
        mojang_parent_json_base64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes($parentPath))
    }
    $report | ConvertTo-Json -Depth 100 -Compress | Write-Output
    Write-Host 'FORGE_1201_47410_OFFICIAL_INSTALLER_AUDIT_PASS'
} finally {
    if ($null -ne $zip) { $zip.Dispose() }
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
}
) {
        throw 'Unable to calculate canonical version.json SHA-1 with Python'
    }
    if ($profileSha1 -cne '264c35035192059f9ca3313461c7dc5ef222380e' -or
        $versionRawSha1 -cne '7df0e0f336b41bda764f1e863b56872faee1caf8' -or
        $versionCanonicalSha1 -cne '5d364cc8a019074aaf84198e722187e784520790') {
        throw 'Official Forge 47.4.10 profile/version metadata fingerprint mismatch'
    }
    foreach ($raw in @($profile.processors)) {
        $sidesProperty = $raw.PSObject.Properties['sides']
        $sides = @()
        if ($null -ne $sidesProperty -and $null -ne $sidesProperty.Value) { $sides = @($sidesProperty.Value) }
        if ($sides.Count -gt 0 -and $sides -notcontains 'client') { continue }
        $classpathProperty = $raw.PSObject.Properties['classpath']
        $argsProperty = $raw.PSObject.Properties['args']
        $outputsProperty = $raw.PSObject.Properties['outputs']
        $classpath = if ($null -ne $classpathProperty) { @($classpathProperty.Value) } else { @() }
        $arguments = if ($null -ne $argsProperty) { @($argsProperty.Value) } else { @() }
        $processorOutputs = if ($null -ne $outputsProperty) { $outputsProperty.Value } else { $null }
        $processors += [ordered]@{
            jar = [string]$raw.jar
            sides = $sides
            classpath = $classpath
            args = $arguments
            outputs = $processorOutputs
        }
    }
    $expectedJars = @(
        'net.minecraftforge:installertools:1.4.1',
        'net.minecraftforge:installertools:1.4.1',
        'net.minecraftforge:installertools:1.4.1',
        'net.minecraftforge:jarsplitter:1.1.4',
        'net.minecraftforge:ForgeAutoRenamingTool:0.1.22:all',
        'net.minecraftforge:binarypatcher:1.1.1'
    )
    $actualJars = @($processors | ForEach-Object { [string]$_.jar })
    if ($actualJars.Count -ne 6 -or [string]::Join('|',$actualJars) -cne [string]::Join('|',$expectedJars)) {
        throw "Forge 47.4.10 client processor graph mismatch: $([string]::Join(' -> ',$actualJars))"
    }
    if ($profile.libraries.Count -ne 36 -or $derived.libraries.Count -ne 29) {
        throw 'Forge 47.4.10 library inventory count mismatch'
    }
    $patched = ([string]$profile.data.PATCHED_SHA.client).Trim("'")
    $slim = ([string]$profile.data.MC_SLIM_SHA.client).Trim("'")
    $extra = ([string]$profile.data.MC_EXTRA_SHA.client).Trim("'")
    if ($patched -cne '4d8a9a63dc16a45d7fc5c54c627234f601d0cc17' -or
        $slim -cne 'de86b035d2da0f78940796bb95c39a932ed84834' -or
        $extra -cne '8c5a95cbce940cfdb304376ae9fea47968d02587') {
        throw 'Forge 47.4.10 generated client output SHA-1 metadata mismatch'
    }
    $outputs = @()
    foreach ($processor in $processors) {
        if ($null -ne $processor.outputs) {
            foreach ($property in $processor.outputs.PSObject.Properties) {
                $outputs += [ordered]@{processor=$processor.jar;path=$property.Name;sha1=[string]$property.Value}
            }
        }
    }
    $profileLibraries = @($profile.libraries | ForEach-Object { [string]$_.name })
    $derivedLibraries = @($derived.libraries | ForEach-Object { [string]$_.name })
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
        mojang_parent_version_url = [string]$parentEntry[0].url
        mojang_parent_java_major = [int]$parent.javaVersion.majorVersion
        minecraft = $profile.minecraft
        forge = '47.4.10'
        java_major = 17
        main_class = [string]$derived.mainClass
        processor_count = $processors.Count
        processors = $processors
        processor_outputs = $outputs
        profile_library_count = $profileLibraries.Count
        profile_libraries = $profileLibraries
        derived_library_count = $derivedLibraries.Count
        derived_libraries = $derivedLibraries
        profile_data = $data
        installer_profile_base64 = [Convert]::ToBase64String($profileBytes)
        version_json_base64 = [Convert]::ToBase64String($versionBytes)
        mojang_parent_json_base64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes($parentPath))
    }
    $report | ConvertTo-Json -Depth 100 -Compress | Write-Output
    Write-Host 'FORGE_1201_47410_OFFICIAL_INSTALLER_AUDIT_PASS'
} finally {
    if ($null -ne $zip) { $zip.Dispose() }
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
}
) {
        throw 'Unable to calculate canonical version.json SHA-1 with Python'
    }

    if ($profileSha1 -cne '264c35035192059f9ca3313461c7dc5ef222380e' -or
        $versionRawSha1 -cne '7df0e0f336b41bda764f1e863b56872faee1caf8' -or
        $versionCanonicalSha1 -cne '5d364cc8a019074aaf84198e722187e784520790') {
        throw 'Official Forge 47.4.10 profile/version metadata fingerprint mismatch'
    }
    $processors = @()
    foreach ($raw in @($profile.processors)) {
        $sidesProperty = $raw.PSObject.Properties['sides']
        $sides = @()
        if ($null -ne $sidesProperty -and $null -ne $sidesProperty.Value) { $sides = @($sidesProperty.Value) }
        if ($sides.Count -gt 0 -and $sides -notcontains 'client') { continue }
        $classpathProperty = $raw.PSObject.Properties['classpath']
        $argsProperty = $raw.PSObject.Properties['args']
        $outputsProperty = $raw.PSObject.Properties['outputs']
        $classpath = if ($null -ne $classpathProperty) { @($classpathProperty.Value) } else { @() }
        $arguments = if ($null -ne $argsProperty) { @($argsProperty.Value) } else { @() }
        $processorOutputs = if ($null -ne $outputsProperty) { $outputsProperty.Value } else { $null }
        $processors += [ordered]@{
            jar = [string]$raw.jar
            sides = $sides
            classpath = $classpath
            args = $arguments
            outputs = $processorOutputs
        }
    }
    $outputs = @()
    foreach ($processor in $processors) {
        if ($null -ne $processor.outputs) {
            foreach ($property in $processor.outputs.PSObject.Properties) {
                $outputs += [ordered]@{processor=$processor.jar;path=$property.Name;sha1=[string]$property.Value}
            }
        }
    }
    $profileLibraries = @($profile.libraries | ForEach-Object { [string]$_.name })
    $derivedLibraries = @($derived.libraries | ForEach-Object { [string]$_.name })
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
        mojang_parent_version_url = [string]$parentEntry[0].url
        mojang_parent_java_major = [int]$parent.javaVersion.majorVersion
        minecraft = $profile.minecraft
        forge = '47.4.10'
        java_major = 17
        main_class = [string]$derived.mainClass
        processor_count = $processors.Count
        processors = $processors
        processor_outputs = $outputs
        profile_library_count = $profileLibraries.Count
        profile_libraries = $profileLibraries
        derived_library_count = $derivedLibraries.Count
        derived_libraries = $derivedLibraries
        profile_data = $data
        installer_profile_base64 = [Convert]::ToBase64String($profileBytes)
        version_json_base64 = [Convert]::ToBase64String($versionBytes)
        mojang_parent_json_base64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes($parentPath))
    }
    $report | ConvertTo-Json -Depth 100 -Compress | Write-Output
    Write-Host 'FORGE_1201_47410_OFFICIAL_INSTALLER_AUDIT_PASS'
} finally {
    if ($null -ne $zip) { $zip.Dispose() }
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
}
) {
        throw 'Unable to calculate canonical version.json SHA-1 with Python'
    }
    if ($profileSha1 -cne '264c35035192059f9ca3313461c7dc5ef222380e' -or
        $versionRawSha1 -cne '7df0e0f336b41bda764f1e863b56872faee1caf8' -or
        $versionCanonicalSha1 -cne '5d364cc8a019074aaf84198e722187e784520790') {
        throw 'Official Forge 47.4.10 profile/version metadata fingerprint mismatch'
    }
    $processors = @()
    foreach ($raw in @($profile.processors)) {
        $sidesProperty = $raw.PSObject.Properties['sides']
        $sides = @()
        if ($null -ne $sidesProperty -and $null -ne $sidesProperty.Value) { $sides = @($sidesProperty.Value) }
        if ($sides.Count -gt 0 -and $sides -notcontains 'client') { continue }
        $classpathProperty = $raw.PSObject.Properties['classpath']
        $argsProperty = $raw.PSObject.Properties['args']
        $outputsProperty = $raw.PSObject.Properties['outputs']
        $classpath = if ($null -ne $classpathProperty) { @($classpathProperty.Value) } else { @() }
        $arguments = if ($null -ne $argsProperty) { @($argsProperty.Value) } else { @() }
        $processorOutputs = if ($null -ne $outputsProperty) { $outputsProperty.Value } else { $null }
        $processors += [ordered]@{
            jar = [string]$raw.jar
            sides = $sides
            classpath = $classpath
            args = $arguments
            outputs = $processorOutputs
        }
    }
    $expectedJars = @(
        'net.minecraftforge:installertools:1.4.1',
        'net.minecraftforge:installertools:1.4.1',
        'net.minecraftforge:installertools:1.4.1',
        'net.minecraftforge:jarsplitter:1.1.4',
        'net.minecraftforge:ForgeAutoRenamingTool:0.1.22:all',
        'net.minecraftforge:binarypatcher:1.1.1'
    )
    $actualJars = @($processors | ForEach-Object { [string]$_.jar })
    if ($actualJars.Count -ne 6 -or [string]::Join('|',$actualJars) -cne [string]::Join('|',$expectedJars)) {
        throw "Forge 47.4.10 client processor graph mismatch: $([string]::Join(' -> ',$actualJars))"
    }
    if ($profile.libraries.Count -ne 36 -or $derived.libraries.Count -ne 29) {
        throw 'Forge 47.4.10 library inventory count mismatch'
    }
    $patched = ([string]$profile.data.PATCHED_SHA.client).Trim("'")
    $slim = ([string]$profile.data.MC_SLIM_SHA.client).Trim("'")
    $extra = ([string]$profile.data.MC_EXTRA_SHA.client).Trim("'")
    if ($patched -cne '4d8a9a63dc16a45d7fc5c54c627234f601d0cc17' -or
        $slim -cne 'de86b035d2da0f78940796bb95c39a932ed84834' -or
        $extra -cne '8c5a95cbce940cfdb304376ae9fea47968d02587') {
        throw 'Forge 47.4.10 generated client output SHA-1 metadata mismatch'
    }
    $outputs = @()
    foreach ($processor in $processors) {
        if ($null -ne $processor.outputs) {
            foreach ($property in $processor.outputs.PSObject.Properties) {
                $outputs += [ordered]@{processor=$processor.jar;path=$property.Name;sha1=[string]$property.Value}
            }
        }
    }
    $profileLibraries = @($profile.libraries | ForEach-Object { [string]$_.name })
    $derivedLibraries = @($derived.libraries | ForEach-Object { [string]$_.name })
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
        mojang_parent_version_url = [string]$parentEntry[0].url
        mojang_parent_java_major = [int]$parent.javaVersion.majorVersion
        minecraft = $profile.minecraft
        forge = '47.4.10'
        java_major = 17
        main_class = [string]$derived.mainClass
        processor_count = $processors.Count
        processors = $processors
        processor_outputs = $outputs
        profile_library_count = $profileLibraries.Count
        profile_libraries = $profileLibraries
        derived_library_count = $derivedLibraries.Count
        derived_libraries = $derivedLibraries
        profile_data = $data
        installer_profile_base64 = [Convert]::ToBase64String($profileBytes)
        version_json_base64 = [Convert]::ToBase64String($versionBytes)
        mojang_parent_json_base64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes($parentPath))
    }
    $report | ConvertTo-Json -Depth 100 -Compress | Write-Output
    Write-Host 'FORGE_1201_47410_OFFICIAL_INSTALLER_AUDIT_PASS'
} finally {
    if ($null -ne $zip) { $zip.Dispose() }
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
}
) {
        throw 'Unable to calculate canonical version.json SHA-1 with Python'
    }

    if ($profileSha1 -cne '264c35035192059f9ca3313461c7dc5ef222380e' -or
        $versionRawSha1 -cne '7df0e0f336b41bda764f1e863b56872faee1caf8' -or
        $versionCanonicalSha1 -cne '5d364cc8a019074aaf84198e722187e784520790') {
        throw 'Official Forge 47.4.10 profile/version metadata fingerprint mismatch'
    }
    $processors = @()
    foreach ($raw in @($profile.processors)) {
        $sidesProperty = $raw.PSObject.Properties['sides']
        $sides = @()
        if ($null -ne $sidesProperty -and $null -ne $sidesProperty.Value) { $sides = @($sidesProperty.Value) }
        if ($sides.Count -gt 0 -and $sides -notcontains 'client') { continue }
        $classpathProperty = $raw.PSObject.Properties['classpath']
        $argsProperty = $raw.PSObject.Properties['args']
        $outputsProperty = $raw.PSObject.Properties['outputs']
        $classpath = if ($null -ne $classpathProperty) { @($classpathProperty.Value) } else { @() }
        $arguments = if ($null -ne $argsProperty) { @($argsProperty.Value) } else { @() }
        $processorOutputs = if ($null -ne $outputsProperty) { $outputsProperty.Value } else { $null }
        $processors += [ordered]@{
            jar = [string]$raw.jar
            sides = $sides
            classpath = $classpath
            args = $arguments
            outputs = $processorOutputs
        }
    }
    $outputs = @()
    foreach ($processor in $processors) {
        if ($null -ne $processor.outputs) {
            foreach ($property in $processor.outputs.PSObject.Properties) {
                $outputs += [ordered]@{processor=$processor.jar;path=$property.Name;sha1=[string]$property.Value}
            }
        }
    }
    $profileLibraries = @($profile.libraries | ForEach-Object { [string]$_.name })
    $derivedLibraries = @($derived.libraries | ForEach-Object { [string]$_.name })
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
        mojang_parent_version_url = [string]$parentEntry[0].url
        mojang_parent_java_major = [int]$parent.javaVersion.majorVersion
        minecraft = $profile.minecraft
        forge = '47.4.10'
        java_major = 17
        main_class = [string]$derived.mainClass
        processor_count = $processors.Count
        processors = $processors
        processor_outputs = $outputs
        profile_library_count = $profileLibraries.Count
        profile_libraries = $profileLibraries
        derived_library_count = $derivedLibraries.Count
        derived_libraries = $derivedLibraries
        profile_data = $data
        installer_profile_base64 = [Convert]::ToBase64String($profileBytes)
        version_json_base64 = [Convert]::ToBase64String($versionBytes)
        mojang_parent_json_base64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes($parentPath))
    }
    $report | ConvertTo-Json -Depth 100 -Compress | Write-Output
    Write-Host 'FORGE_1201_47410_OFFICIAL_INSTALLER_AUDIT_PASS'
} finally {
    if ($null -ne $zip) { $zip.Dispose() }
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
}
