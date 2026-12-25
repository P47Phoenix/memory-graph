' Shapes: every declaration the extractor knows.
Option Strict On
Imports System.Runtime.InteropServices

<Assembly: CLSCompliant(True)>

Namespace Acme.Shapes

    Public Enum Color As Byte
        Red
        Green = 1 +
            1
        <Obsolete("x")> Blue
        [End] = &HFF : Last
    End Enum

    Public Delegate Function Scale(ByVal factor As Double) As Double

    Public Interface IShape
        ReadOnly Property Area As Double
        Function Describe(Optional ByVal verbose As Boolean = False) As String
        Sub Reset()
        Event Changed As EventHandler
    End Interface

    <Serializable()>
    Public MustInherit Class Shape(Of T As {Class, New})
        Implements IShape

        Private Const Sides As Integer = 4, Prefix$ = "Class Nope"
        Private ReadOnly _names As New List(Of String) From {
            "Sub A()",
            "End Class"
        }
        Dim a, b As Integer, c() As Double = {1, 2}
        Protected Friend WithEvents Watcher As FileSystemWatcher

        Public Event Changed As EventHandler Implements IShape.Changed

        Public Sub New(ByVal name As String)
            _names.Add(name)
            _names.ForEach(Sub(x)
                               Console.WriteLine(x)
                           End Sub)
        End Sub

        Public MustOverride ReadOnly Property Area As Double _
            Implements IShape.Area

        Public Property Title As String = "none"

        Default Public Property Item(ByVal index As Integer) As String
            Get
                Return _names(index)
            End Get
            Private Set(ByVal value As String)
                _names(index) = value
            End Set
        End Property

        Public Custom Event Moved As EventHandler
            AddHandler(ByVal value As EventHandler)
            End AddHandler
            RemoveHandler(ByVal value As EventHandler)
            End RemoveHandler
            RaiseEvent(ByVal sender As Object, ByVal e As EventArgs)
            End RaiseEvent
        End Event

        Public Overridable Function Describe(
            Optional ByVal verbose As Boolean = False
        ) As String Implements IShape.Describe
            Dim f = Function(n) n + 1
            Dim g = Function(n)
                        Return n
                    End Function
            If verbose Then Return $"{Title.Replace("}", "'")}: {Area:0.0}"
            Dim doc = <shape name=<%= Title %>>
                          Public Class NotVb
                          don't
                      </shape>
            Return "End Function"
        End Function

        Public MustOverride Sub Reset() Implements IShape.Reset

        Public Shared Operator +(ByVal l As Shape(Of T), ByVal r As Shape(Of T)) As Double
            Return l.Area + r.Area
        End Operator

        Public Shared Widening Operator CType(ByVal s As Shape(Of T)) As String
            Return s.Title
        End Operator

        Private Structure Point
            Public X, Y As Double
        End Structure
    End Class

    Friend Module Native
        <DllImport("user32.dll")>
        Public Function MessageBeep(ByVal kind As UInteger) As Boolean
        End Function
        Declare Auto Function GetTick Lib "kernel32" () As Integer
        Async Function LoadAsync() As Task
            Await Task.Delay(1)
        End Function
#If DEBUG Then
        Sub Trace(ByVal message As String)
#Else
        Sub Trace(ByVal message As Object)
#End If
            Debug.Print(message)
        End Sub
#If False Then
        Sub Never()
            don't "parse this
#End If
    End Module
End Namespace
