param([ValidateSet('Install','Restore')][string]$Action='Install',
      [string]$Mods='D:\gta6\gta6\mods')
$ErrorActionPreference='Stop'
function Assert-GameClosed {
    if(Get-Process -Name darner,game_scarlett_master,gta6 -ErrorAction SilentlyContinue){throw 'Exit Darner and game first.'}
}
Assert-GameClosed
$stable=Join-Path $Mods 'ncm_wheel.asi'
$backup=Join-Path $Mods 'ncm_wheel.asi.v12-disabled'
$test=Join-Path $Mods 'ncm_native.asi'
$src=Join-Path $PSScriptRoot 'ncm_native.asi'
$expected='0866B6D6F3A60B8601F56AE973E1FC84DEB5017C6B45B1E4B2582F13AC15BCB6','DC5BC03592154507C18A4D776ED31A952493A39DC0AB38953ED49CFB161CF0DB'
if($Action -eq 'Install'){
    if((Get-FileHash -LiteralPath $stable).Hash -notin $expected){throw 'Unexpected stable ASI.'}
    foreach($name in @($backup,$test,(Join-Path $Mods 'minuo_radio.asi'),(Join-Path $Mods 'vi_radio.asi'))){
        if(Test-Path -LiteralPath $name){throw "Conflict: $name"}
    }
    if(!(Test-Path -LiteralPath (Join-Path $Mods 'ViceHook.dll'))){throw 'No ViceHook'}
    $hash=(Get-FileHash -LiteralPath $src).Hash
    Assert-GameClosed
    [IO.File]::Move($stable,$backup)
    try{[IO.File]::Copy($src,$test,$false)}catch{[IO.File]::Move($backup,$stable);throw}
    if((Get-FileHash -LiteralPath $test).Hash -ne $hash){throw 'Verify ASI before starting.'}
    Write-Output "Installed $hash"
}else{
    if((Get-FileHash -LiteralPath $backup).Hash -notin $expected -or (Test-Path -LiteralPath $stable)){throw 'Check v12 backup.'}
    if((Get-FileHash -LiteralPath $test).Hash -notin @((Get-FileHash -LiteralPath $src).Hash,"165E78FD1C96F54073E8EC1AD6142DCC2FCDCF4E4036322F01ED568711774A01")){throw 'Experimental ASI changed.'}
    $off=$test+'.disabled-'+[guid]::NewGuid().ToString('N')
    Assert-GameClosed
    [IO.File]::Move($test,$off)
    try{[IO.File]::Move($backup,$stable)}catch{[IO.File]::Move($off,$test);throw}
    Get-FileHash -LiteralPath $stable
}

