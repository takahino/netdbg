// 逆コンパイルの確かめ（tests/decompile/roundtrip.ps1）の見本: 型づけ（IL では同じ整数や参照になる所を、C# の型に戻す）。
// 値が変わる誤り（`0xFFFFFFFF`、switch の流れ落ち、`as T`、深い評価スタック）は、ビルドのエラーにならないので出力で確かめる。
using System;
using System.Collections.Generic;

namespace Samples
{
    public enum Shade
    {
        None,
        Dark = 2,
        Light = 4,
    }

    public class Node
    {
        public string Name { get; set; }
        public Node Next { get; set; }
    }

    public static class NodeExtensions
    {
        public static int Depth(this Node node) => node.Next == null ? 1 : 1 + node.Next.Depth();
    }

    public abstract class Shape
    {
        public const Shade Negative = (Shade)(-3);
        private volatile bool ready;

        public string State(bool next)
        {
            string before = ready ? "ready" : "waiting";
            ready = next;
            return before + (ready ? "+" : "-");
        }
    }

    public class Round : Shape
    {
    }

    public class Square : Shape
    {
    }

    public static class Program
    {
        // `ldc.i4.m1; conv.u8` は 32 ビットのゼロ拡張。
        public static long Mask(long n) => ~n & 0xFFFFFFFF;

        // 符号の混ざる 64 ビットの演算。
        public static ulong Mix(uint crc, long position, long stamp)
        {
            unchecked
            {
                var value = ((ulong)crc << 32) ^ (ulong)position ^ (ulong)stamp;
                value ^= value >> 30;
                value *= 0xBF58476D1CE4E5B9UL;
                return value ^ (value >> 31);
            }
        }

        public static long Join(int high, int low) => (long)(((ulong)(uint)high << 32) | (uint)low);

        // 節から節への流れ落ちと、うしろの文。
        public static string Fall(int kind, bool skip)
        {
            string text = "";
            switch (kind)
            {
                case 1:
                    text += "one ";
                    if (skip) break;
                    goto case 2;
                case 2:
                    text += "two ";
                    break;
                case 5:
                    goto default;
                default:
                    text += "other ";
                    break;
            }
            return text + "end";
        }

        // 合わない型は null になる（キャストと違って例外にならない）。
        public static T Only<T>(object value) where T : class => value as T;

        public static string Pick(bool round)
        {
            Shape shape = round ? (Shape)new Round() : new Square();
            return shape.GetType().Name + shape.State(true) + shape.State(false);
        }

        public static string Flags(Shade first, Shade second, int raw)
        {
            object boxed = Shade.Light;
            bool same = first == second || (int)first == raw;
            Shade joined = same ? first | second : Shade.None;
            return boxed + " " + joined + " " + ((int)first ^ raw) + " " + (int)Shape.Negative;
        }

        public static double Grid(int rows)
        {
            double[,] grid = new double[rows, 2];
            for (int i = 0; i < rows; i++)
            {
                grid[i, 1] = i * 1.5;
            }
            return grid[rows - 1, 1];
        }

        public static string Walk(Node node) => (node?.Depth() ?? -1) + " " + (node?.Next?.Name?.Length ?? 0);

        public static string Deep(int a, bool b) => string.Concat(new object[]
        {
            a, b ? 1 : 2, a + (b ? 3 : 4), b ? "x" : "y", Add(a, b ? 1 : 2, a, b ? 3 : 4, a, b ? 5 : 6, a, b ? 7 : 8, a, b ? 9 : 10, a, b ? 11 : 12, a, b ? 13 : 14, a, b ? 15 : 16, a, b ? 17 : 18),
        });

        private static string Add(int a, int b, int c, int d, int e, int f, int g, int h, int i, int j, int k, int l, int m, int n, int o, int p, int q, int r)
            => a + "," + b + "," + c + "," + d + "," + e + "," + f + "," + g + "," + h + "," + i + "," + j + "," + k + "," + l + "," + m + "," + n + "," + o + "," + p + "," + q + "," + r;

        public static int Main()
        {
            Console.WriteLine(Mask(5) + " " + Mask(-1) + " " + Mix(7, -9, 11) + " " + Join(-2, -3));
            foreach (int kind in new[] { 1, 2, 5, 9 })
            {
                Console.WriteLine(Fall(kind, true) + " / " + Fall(kind, false));
            }
            Console.WriteLine((Only<string>("text") ?? "null") + " " + (Only<string>(new Node()) == null));
            Console.WriteLine(Pick(true) + " " + Pick(false) + " " + Flags(Shade.Dark, Shade.Light, 2) + " " + Flags(Shade.Dark, Shade.Light, 7));
            Console.WriteLine(Grid(3) + " " + Walk(null) + " " + Walk(new Node { Next = new Node { Name = "abc" } }));
            Console.WriteLine(Deep(4, true) + " " + Deep(5, false));
            return 0;
        }
    }
}
