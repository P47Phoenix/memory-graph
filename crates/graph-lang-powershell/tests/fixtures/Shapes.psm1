#Requires -Version 5.1
<#
.SYNOPSIS
    Shapes: a fixture with every kind of symbol. function Nope { }
#>
using namespace System.Collections.Generic

enum Color {
    Red
    Green = 2
    Blue; Alpha = 8
}

[Flags()] enum Sides : byte {
    None = 0
    Left = 1
}

class Shape {
    [string] $Name
    hidden [int] $Sides = 0
    static [int] $Count = 0
    [ValidateNotNull()]
    [hashtable] $Tags = @{
        Kind = 'shape'
    }

    Shape() {
        $this.Name = 'shape'
    }

    Shape([string] $name, [int] $sides) {
        $this.Name = $name
        $this.Sides = $sides
        [Shape]::Count++
    }

    [double] Area() {
        return 0
    }

    [string] ToString() {
        return "$($this.Name): $($this.Area()) }"
    }

    static [Shape] Parse([string] $text) {
        $parts = $text -split ':'
        return [Shape]::new($parts[0], [int] $parts[1])
    }

    hidden [void] Reset() { $this.Sides = 0 }
}

class Circle : Shape {
    [double] $Radius

    Circle([double] $radius) : base('circle', 0) {
        $this.Radius = $radius
    }

    [double] Area() {
        return [Math]::PI * $this.Radius * $this.Radius
    }
}

function Get-Area {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory, ValueFromPipeline)]
        [Shape] $Shape
    )
    process {
        $Shape.Area()
    }
}

function New-Circle([double] $Radius = 1) {
    function Assert-Positive($n) {
        if ($n -le 0) { throw "not positive: $n }" }
    }
    Assert-Positive $Radius
    [Circle]::new($Radius)
}

filter Select-Round { if ($_ -is [Circle]) { $_ } }

function global:Reset-Shapes {
    $script:cache = @'
function Nope2 { }
'@
    [Shape]::Count = 0 # reset }
}

workflow Invoke-Batch {
    param([string[]] $Names)
    foreach -parallel ($n in $Names) { $n }
}

configuration WebServer {
    Node 'localhost' {
        WindowsFeature IIS { Ensure = 'Present'; Name = 'Web-Server' }
    }
}

Export-ModuleMember -Function Get-Area, New-Circle
