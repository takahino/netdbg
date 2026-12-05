// 逆コンパイルの確かめ（tests/decompile/roundtrip.ps1）の見本: ビルドは通るが、意味が変わりやすい書き方。
// 逆コンパイルした C# をコンパイルし直して動かし、出力がこのプログラムと同じになることを確かめる。
using System;
using System.Collections.Generic;

namespace Samples
{
    public struct Size
    {
        public int Width;
        public string Unit;

        public Size(int width, string unit)
        {
            Width = width;
            Unit = unit;
        }
    }

    public class Node
    {
        public string Name;
        public Node Next { get; set; }
        public int Count { get; set; }
        public int? Limit { get; set; }
        public Size Size;

        public string Text()
        {
            return Name;
        }
    }

    public static class NodeExtensions
    {
        public static string Label(this Node node)
        {
            return node.Name;
        }

        public static int Depth(this Node node)
        {
            return node.Count + 1;
        }
    }

    internal static class Program
    {
        // x が null でなく P が null のとき、`?:` は null、`?? d` は d。
        static string Property(Node x)
        {
            return x != null ? x.Text() : "none";
        }

        static string Field(Node x)
        {
            string text = x == null ? "none" : x.Name;
            return "[" + text + "]";
        }

        static string Both(Node x)
        {
            return (x?.Name ?? "a") + (x != null ? x.Name : "b");
        }

        static string Chain(Node x)
        {
            var next = x.Next;
            return Show(next != null ? next.Next?.Name : "chain");
        }

        static string Branch(Node x)
        {
            if (x == null)
            {
                return "none";
            }
            return x.Name;
        }

        static string Assigned(Node x)
        {
            string result;
            if (x != null)
            {
                result = x.Text();
            }
            else
            {
                result = "none";
            }
            return Show(result);
        }

        static string Extension(Node x)
        {
            return Show(x != null ? x.Label() : "none") + (x != null ? x.Depth() : -1) + (x?.Depth() ?? -2);
        }

        // Nullable のプロパティも、null のときに d にならない。
        static string Nullable(Node x)
        {
            int? limit = x != null ? x.Limit : 7;
            int? other = x?.Limit ?? 8;
            return Show(limit) + Show(other);
        }

        static string Values(Node x)
        {
            return Show(x?.Count ?? 5) + Show(x != null ? x.Count : 6) + Show(x?.Size.Width ?? 3) + Show(x != null ? x.Size.Unit : "u");
        }

        static string OfNullable(Size? size)
        {
            return Show(size.HasValue ? size.Value.Unit : "none") + Show(size?.Unit ?? "unit") + Show(size?.Width ?? 4);
        }

        static string ReceiverOfNullable(Size? size)
        {
            return Show(!size.HasValue ? "none" : size.GetValueOrDefault().Unit);
        }

        static string Elements(string[] names, int[] counts)
        {
            return Show(names != null ? names[0] : "none") + Show(counts != null ? counts[0] : 9) + Show(names?[0] ?? "x") + Show(counts?[0] ?? 8);
        }

        static string Call(Func<string> f)
        {
            return Show(f != null ? f() : "none") + Show(f?.Invoke() ?? "default");
        }

        static T Generic<T>(List<T> list, T fallback)
        {
            return list != null ? list[0] : fallback;
        }

        static string Show(object value)
        {
            return value == null ? "<null>" : "<" + value + ">";
        }

        // ループの中の変数は、回るたびに別のもの。
        static void OutInLoop(Dictionary<int, string> map, List<Func<string>> results)
        {
            for (int i = 0; i < 3; i++)
            {
                string found;
                if (map.TryGetValue(i, out found))
                {
                    results.Add(() => "out " + found);
                }
            }
        }

        static void OutVar(List<int> keys, Dictionary<int, string> map, List<Func<string>> results)
        {
            foreach (int key in keys)
            {
                if (map.TryGetValue(key, out var found) && found != null)
                {
                    Use(found);
                    results.Add(() => "var " + found + key);
                }
            }
        }

        static void TryInLoop(string[] texts, List<Func<string>> results)
        {
            foreach (string text in texts)
            {
                int number;
                try
                {
                    number = int.Parse(text);
                }
                catch (FormatException)
                {
                    number = -1;
                }
                results.Add(() => "try " + number);
            }
        }

        static void IfInLoop(int count, List<Func<string>> results)
        {
            int i = 0;
            while (i < count)
            {
                string text;
                if (i % 2 == 0)
                {
                    text = "even";
                    Use(text);
                }
                else
                {
                    text = "odd";
                    Use(text);
                    Use(text);
                }
                int index = i;
                results.Add(() => text + index);
                i++;
            }
        }

        // ラムダの中でしか使わない変数。書き換えは、その回のラムダどうしだけで共有する。
        static void OnlyInLambdas(List<Func<string>> results)
        {
            for (int i = 0; i < 2; i++)
            {
                int calls = 0;
                results.Add(() => "calls " + (++calls));
                results.Add(() => "again " + (++calls));
            }
        }

        // 入れ子のループの、外側の回ごとの変数。
        static void Nested(Dictionary<int, string> map, List<Func<string>> results)
        {
            for (int i = 0; i < 2; i++)
            {
                string outer;
                map.TryGetValue(i, out outer);
                for (int j = 0; j < 2; j++)
                {
                    string inner;
                    map.TryGetValue(j, out inner);
                    results.Add(() => "nested " + outer + inner);
                    outer += "!";
                }
            }
        }

        // ループの外の変数は、最初の代入がループの中でも、すべての回で共有する。
        static void SharedOutside(List<Func<string>> results)
        {
            string shared;
            for (int i = 0; i < 3; i++)
            {
                shared = "shared " + i;
                Use(shared);
                results.Add(() => shared);
            }
        }

        static void LocalFunction(Dictionary<int, string> map, List<Func<string>> results)
        {
            for (int i = 0; i < 3; i++)
            {
                string found;
                if (map.TryGetValue(i, out found))
                {
                    string Get()
                    {
                        return "local " + found;
                    }
                    results.Add(Get);
                }
            }
        }

        static void SwitchInLoop(List<Func<string>> results)
        {
            for (int i = 0; i < 4; i++)
            {
                string text;
                switch (i)
                {
                    case 0:
                        text = "zero";
                        Use(text);
                        break;
                    case 1:
                        text = "one";
                        break;
                    case 2:
                        text = "two";
                        Use("2");
                        break;
                    default:
                        continue;
                }
                results.Add(() => "switch " + text);
            }
        }

        static int used;

        static void Use(string text)
        {
            used += text.Length;
        }

        static void Main()
        {
            var empty = new Node();
            var full = new Node { Name = "n", Count = 2, Limit = 3, Size = new Size(4, "cm"), Next = new Node { Name = "m", Next = empty } };
            foreach (Node x in new[] { null, empty, full })
            {
                Console.WriteLine(Show(Property(x)) + Field(x) + Both(x) + Show(Branch(x)) + Assigned(x) + Extension(x) + Nullable(x) + Values(x));
            }
            Console.WriteLine(Chain(empty) + Chain(full) + Chain(full.Next));
            foreach (Size? size in new Size?[] { null, new Size(1, null), new Size(2, "mm") })
            {
                Console.WriteLine(OfNullable(size) + ReceiverOfNullable(size));
            }
            Console.WriteLine(Elements(null, null) + Elements(new string[1], new int[1]) + Elements(new[] { "e" }, new[] { 1 }));
            Console.WriteLine(Call(null) + Call(() => null) + Call(() => "c"));
            Console.WriteLine(Show(Generic<string>(null, "g")) + Show(Generic(new List<string> { null }, "g")) + Generic(null, 1) + Generic(new List<int> { 2 }, 1));

            var map = new Dictionary<int, string> { { 0, "a" }, { 1, "b" }, { 2, "c" } };
            var results = new List<Func<string>>();
            OutInLoop(map, results);
            OutVar(new List<int> { 0, 1, 5 }, map, results);
            TryInLoop(new[] { "1", "x", "3" }, results);
            IfInLoop(3, results);
            OnlyInLambdas(results);
            Nested(map, results);
            SharedOutside(results);
            LocalFunction(map, results);
            SwitchInLoop(results);
            foreach (Func<string> result in results)
            {
                Console.WriteLine(result());
            }
            Console.WriteLine(used);
        }
    }
}
