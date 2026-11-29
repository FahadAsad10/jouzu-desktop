param(
 [Parameter(Mandatory=$true)][string]$InstallRoot,
 [switch]$Prepare,
 [switch]$Report,
 [switch]$Install
)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)
$deadline = [DateTime]::UtcNow.AddSeconds(30)
$managed = if ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA 'Shisa.ai\JouzuDesktop\tools\git' } else { $null }
$bundled = Join-Path $InstallRoot 'runtime\git\installed'

# Returns nothing, or the path and version of a Git for Windows tree that is signed and runs.
function Get-GitEnvironment([string]$Root) {
 if (-not $Root) { return $null }
 $versions = @{}
 foreach ($entry in @(@('bash','bin\bash.exe'), @('git','cmd\git.exe'))) {
  if ([DateTime]::UtcNow -gt $deadline) { return $null }
  $file = Join-Path $Root $entry[1]
  if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { return $null }
  $signature = Get-AuthenticodeSignature -LiteralPath $file
  if ($signature.Status -ne 'Valid') { return $null }
  $info = New-Object System.Diagnostics.ProcessStartInfo
  $info.FileName = $file
  $info.Arguments = '--version'
  $info.UseShellExecute = $false
  $info.CreateNoWindow = $true
  $info.RedirectStandardOutput = $true
  $info.RedirectStandardError = $true
  $process = New-Object System.Diagnostics.Process
  $process.StartInfo = $info
  try {
   [void]$process.Start()
   $stdout = $process.StandardOutput.ReadToEndAsync()
   $stderr = $process.StandardError.ReadToEndAsync()
   if (-not $process.WaitForExit(10000)) { $process.Kill(); return $null }
   if ($process.ExitCode -ne 0) { return $null }
   $versions[$entry[0]] = ($stdout.Result + $stderr.Result).Trim().Split("`n")[0].Trim()
  } catch { return $null } finally { $process.Dispose() }
 }
 return [pscustomobject]@{ path = (Join-Path $Root 'bin\bash.exe'); root = $Root; bash = $versions['bash']; git = $versions['git'] }
}

# A refusal the host shows as it is: one line on stderr, not PowerShell's error record, which the
# console wraps at its width.
function Stop-Refused([string]$Text) {
 [Console]::Error.WriteLine($Text)
 exit 1
}

# Why a prepared tree is not usable, in words: the first check Get-GitEnvironment fails.
function Get-GitProblem([string]$Root) {
 foreach ($entry in @('bin\bash.exe', 'cmd\git.exe')) {
  $file = Join-Path $Root $entry
  if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { return "$entry is missing after extraction." }
  $status = (Get-AuthenticodeSignature -LiteralPath $file).Status
  if ($status -ne 'Valid') { return "the signature of $entry is not valid ($status)." }
 }
 if ([DateTime]::UtcNow -gt $deadline) { return 'checking the extracted programs took longer than 30 seconds.' }
 return 'the extracted programs do not run.'
}

# The roots this PC could keep a Git in. A root is a candidate whether or not a Git runs from it, so a
# copy that is there but does not run can be told apart from no copy at all.
function Get-SystemRoots {
 $roots = @()
 foreach ($base in @($env:ProgramFiles, ${env:ProgramFiles(x86)})) {
  if ($base) { $roots += Join-Path $base 'Git' }
 }
 foreach ($directory in ($env:PATH -split ';')) {
  if ($directory -and (Test-Path -LiteralPath (Join-Path $directory 'git.exe') -PathType Leaf)) {
   $roots += [IO.Path]::GetFullPath((Join-Path $directory '..'))
  }
 }
 return ($roots | Select-Object -Unique)
}

# A system Git is reported so the interface can offer it, never used on its own.
function Get-SystemEnvironment {
 foreach ($root in (Get-SystemRoots)) {
  $info = Get-GitEnvironment $root
  if ($info) { return $info }
 }
 return $null
}

# A copy that is on disk but does not run is reported as present, so the interface offers a repair
# rather than an installation.
function Test-CopyPresent([string]$Root) {
 return [bool]($Root -and (Test-Path -LiteralPath $Root -PathType Container))
}
$bundledPresent = Test-CopyPresent $bundled
$managedPresent = Test-CopyPresent $managed
$systemPresent = [bool](@(Get-SystemRoots | Where-Object { Test-CopyPresent $_ }).Count)

$bundledInfo = Get-GitEnvironment $bundled
$managedInfo = Get-GitEnvironment $managed
$systemInfo = Get-SystemEnvironment
$archive = Join-Path (Join-Path $InstallRoot 'runtime\git') 'PortableGit.exe'

if ($Report) {
 $value = [ordered]@{
  bundled = if ($bundledInfo) { [ordered]@{ path = $bundledInfo.path; git = $bundledInfo.git; bash = $bundledInfo.bash } } else { $null }
  managed = if ($managedInfo) { [ordered]@{ path = $managedInfo.path; git = $managedInfo.git; bash = $managedInfo.bash } } else { $null }
  system = if ($systemInfo) { [ordered]@{ path = $systemInfo.path; git = $systemInfo.git; bash = $systemInfo.bash } } else { $null }
  bundled_present = $bundledPresent
  managed_present = $managedPresent
  system_present = $systemPresent
  archive = (Test-Path -LiteralPath $archive -PathType Leaf)
 }
 Write-Output ($value | ConvertTo-Json -Compress -Depth 4)
 exit 0
}

# Jouzu's own copies resolve first. A Git Bash this PC already has answers a launch, and never a
# preparation or an installation.
foreach ($info in @($bundledInfo, $managedInfo)) {
 if ($info) { Write-Output $info.path; exit 0 }
}
if (-not ($Prepare -or $Install)) {
 if ($systemInfo) { Write-Output $systemInfo.path; exit 0 }
 throw 'Git Bash is unavailable. Install it in Jouzu Desktop under Settings, System.'
}

$parent = Join-Path $InstallRoot 'runtime\git'
# Windows refuses a path longer than 259 characters to the extractor and to Git itself. The longest path
# inside the pinned archive below (usr\share\vim\...\fnmatch.vim) is 85 characters: a fact of that archive,
# updated with its digest. A folder whose path leaves less room is refused before anything is downloaded.
$longestEntry = 85
$stageName = 'p-' + [guid]::NewGuid().ToString('N').Substring(0, 8)
$needed = (Join-Path $parent $stageName).Length + 1 + $longestEntry
if ($needed -gt 259) {
 Stop-Refused "The installation folder's path is too long for Git Bash: Windows allows 259 characters in a path, and Git Bash needs $needed here. Use a folder with a shorter path."
}
New-Item -ItemType Directory -Path $parent -Force | Out-Null
if (-not (Test-Path -LiteralPath $archive -PathType Leaf)) {
 if (-not $Install) { throw 'The bundled Git Bash package is missing. Repair the installation.' }
 $url = 'https://github.com/git-for-windows/git/releases/download/v2.55.0.windows.5/PortableGit-2.55.0.5-64-bit.7z.exe'
 Invoke-WebRequest -Uri $url -OutFile $archive
}
$hash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
if ($hash -ne '5aa8a20f6e9abb2c755f0e73c91c687701a46b309ad84a0ca6509380fa4ae290') {
 if (-not $Install) { throw 'PortableGit integrity verification failed' }
 Remove-Item -LiteralPath $archive -Force
 throw 'PortableGit integrity verification failed; the download was discarded'
}
$archiveSignature = Get-AuthenticodeSignature -LiteralPath $archive
if ($archiveSignature.Status -ne 'Valid' -or $archiveSignature.SignerCertificate.Subject -notmatch '(^|, )CN=Johannes Schindelin(,|$)') {
 throw 'PortableGit publisher verification failed'
}
# A downloaded archive carries the mark of the web; it is removed so extraction and later use are not
# blocked by application control.
Unblock-File -LiteralPath $archive -ErrorAction SilentlyContinue
$stage = Join-Path $parent $stageName
$destination = Join-Path $parent 'installed'
$backup = $null
try {
 . (Join-Path $PSScriptRoot 'extract-portable-git.ps1')
 $exitCode = Invoke-PortableGitExtraction $archive $stage
 if ($exitCode -ne 0) { Stop-Refused "PortableGit preparation failed: the archive could not be extracted (exit code $exitCode)." }
 $deadline = [DateTime]::UtcNow.AddSeconds(30)
 if (-not (Get-GitEnvironment $stage)) { Stop-Refused "PortableGit preparation failed: $(Get-GitProblem $stage)" }
 if (Test-Path -LiteralPath $destination) {
  $backup = Join-Path $parent ('replaced-' + [guid]::NewGuid().ToString('N'))
  Move-Item -LiteralPath $destination -Destination $backup
 }
 try { Move-Item -LiteralPath $stage -Destination $destination } catch {
  if ($backup) { Move-Item -LiteralPath $backup -Destination $destination; $backup = $null }
  throw
 }
 if ($backup) { Remove-Item -LiteralPath $backup -Recurse -Force }
 Write-Output (Join-Path $destination 'bin\bash.exe')
} finally {
 if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
}
