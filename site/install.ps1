# Installs preci on Windows.
#
#   irm https://preci.manaschoudhary.dev/install.ps1 | iex
#
# This file only fetches the installer of the newest release, which checks what it downloads, and
# runs it. To read that one first, open the address below.
& {
    $url = 'https://github.com/manaspros/preci/releases/latest/download/install.ps1'
    # Windows PowerShell 5.1 may still start with an older TLS version, which GitHub refuses.
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    try {
        $script = Invoke-RestMethod -Uri $url -UseBasicParsing -ErrorAction Stop
    } catch {
        Write-Host "preci install: the installer could not be downloaded from $url. Nothing was changed. $($_.Exception.Message)" -ForegroundColor Red
        Write-Host 'Next: check your connection, then run the same command again'
        return
    }
    Invoke-Expression $script
}
