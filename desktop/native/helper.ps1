$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
try {
  Add-Type -AssemblyName System.Windows.Forms
  Add-Type -AssemblyName System.Drawing
  $source = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'helper.cs') -Raw -Encoding UTF8
  Add-Type -TypeDefinition $source -ReferencedAssemblies System.Windows.Forms, System.Drawing
  $code = [NativeDesktop.Helper]::Main([string[]]$args)
  exit $code
} catch {
  [Console]::Error.WriteLine($_.Exception.Message)
  exit 2
}
