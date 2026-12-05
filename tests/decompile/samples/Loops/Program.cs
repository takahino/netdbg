using System;
using System.Collections.Generic;

namespace Samples
{
    class Program
    {
        static bool Take(Queue<string> q, out string x) { if (q.Count == 0) { x = null; return false; } x = q.Dequeue(); return true; }
        static int used;
        static void Use(string s) { used += s.Length; }

        static void WhileOut(Queue<string> q, List<Func<string>> results)
        {
            while (Take(q, out var x))
            {
                results.Add(() => "while " + x);
            }
        }
        static void WhileOutContinue(Queue<string> q, List<Func<string>> results)
        {
            while (Take(q, out var x) && x != "z")
            {
                if (x == "b") continue;
                Func<string> f = () => "cont " + x;
                x += "!";
                results.Add(f);
            }
        }
        static void WhilePattern(Queue<object> q, List<Func<string>> results)
        {
            while (q.Count > 0 && q.Dequeue() is string s)
            {
                results.Add(() => "pattern " + s);
            }
        }
        static void ForOut(Queue<string> q, List<Func<string>> results)
        {
            for (int i = 0; Take(q, out var x); i++)
            {
                if (x == "b") continue;
                int k = i;
                results.Add(() => "for " + x + k);
            }
        }
        static void DoUntil(Queue<string> q, List<Func<string>> results)
        {
            while (true)
            {
                string x;
                Take(q, out x);
                results.Add(() => "do " + x);
                Use("d");
                if (x == null) break;
            }
        }
        static void DoUntilContinue(Queue<string> q, List<Func<string>> results)
        {
            while (true)
            {
                string x;
                Take(q, out x);
                results.Add(() => "doc " + x);
                if (x == "b") continue;
                Use("d");
                if (x == null) break;
            }
        }
        static void GotoLoop(Dictionary<int, string> map, List<Func<string>> results)
        {
            int i = 0;
        again:
            {
                string x;
                map.TryGetValue(i, out x);
                results.Add(() => "goto " + x);
            }
            i++;
            if (i < 3) goto again;
            Use("g");
        }
        static void GotoTwo(Dictionary<int, string> map, List<Func<string>> results)
        {
            int i = 0;
        again:
            {
                string x;
                map.TryGetValue(i, out x);
                results.Add(() => "two " + x);
                i++;
                if (x == "a") goto again;
                if (i == 2) goto middle;
                x += "?";
            }
        middle:
            i++;
            if (i < 4) goto again;
            Use("g");
        }
        static void BreakOuter(Dictionary<int, string> map, List<Func<string>> results)
        {
            for (int i = 0; i < 3; i++)
            {
                for (int j = 0; j < 3; j++)
                {
                    string x;
                    if (!map.TryGetValue(j, out x)) goto next;
                    if (i == 2) goto done;
                    results.Add(() => "outer " + x + i);
                    if (j == 1) goto next;
                }
                Use("n");
            next:
                Use("x");
            }
        done:
            Use("o");
        }
        static void ReturnInner(int[] a)
        {
            for (int i = 0; i < 3; i++)
            {
                for (int j = 0; j < a.Length; j++)
                {
                    if (a[j] == 2) return;
                    Console.WriteLine("r" + i + j);
                }
                Console.WriteLine("after");
            }
        }
        static void SwitchExit(int[] a)
        {
            foreach (int v in a)
            {
                switch (v)
                {
                    case 1: Console.WriteLine("one"); break;
                    case 2: goto done;
                    case 3: Console.WriteLine("three"); continue;
                    case 4: Console.WriteLine("four"); break;
                    default: Console.WriteLine("other"); break;
                }
                Console.WriteLine("tail");
            }
        done:
            Console.WriteLine("done");
        }
        static void SwitchReturn(int n)
        {
            for (int i = 0; i < n; i++)
            {
                switch (i)
                {
                    case 0: Console.WriteLine("z"); break;
                    case 1: Console.WriteLine("o"); break;
                    case 2: return;
                    case 3: Console.WriteLine("three"); break;
                }
                Console.WriteLine("tail" + i);
            }
        }
        static int Forever(int n)
        {
            while (true)
            {
                n++;
                if (n % 7 == 0) continue;
                if (n > 20) return n;
                for (; ; )
                {
                    n += 2;
                    if (n % 3 == 0) break;
                    if (n > 50) goto out2;
                }
            }
        out2:
            return -n;
        }
        static void InnerWhileBreakOuter(int[,] a)
        {
            int i = 0;
            while (i < 3)
            {
                int j = 0;
                while (true)
                {
                    if (j == 2) break;
                    if (a[i, j] == 5) { Console.WriteLine("five"); goto end; }
                    j++;
                }
                Console.WriteLine("row" + i);
                i++;
            }
        end:
            Console.WriteLine("end" + i);
        }
        static void TryForever(Queue<string> q, List<Func<string>> results)
        {
            while (true)
            {
                string x;
                try
                {
                    if (!Take(q, out x)) break;
                    if (x == "b") continue;
                }
                finally { Use("f"); }
                results.Add(() => "try " + x);
            }
        }
        static void Main()
        {
            var results = new List<Func<string>>();
            ReturnInner(new[]{1,2,3}); SwitchExit(new[]{1,3,4,9,2,1}); SwitchReturn(5); Console.WriteLine(Forever(0)); Console.WriteLine(Forever(3)); InnerWhileBreakOuter(new int[3,2]{{1,2},{3,5},{6,7}}); TryForever(new Queue<string>(new[]{"a","b","c"}), results);
            WhileOut(new Queue<string>(new[] { "a", "b", "c" }), results);
            WhileOutContinue(new Queue<string>(new[] { "a", "b", "c", "z", "d" }), results);
            WhilePattern(new Queue<object>(new object[] { "a", "b", 1 }), results);
            ForOut(new Queue<string>(new[] { "a", "b", "c" }), results);
            DoUntil(new Queue<string>(new[] { "a", "b", "c" }), results);
            DoUntilContinue(new Queue<string>(new[] { "a", "b", "c" }), results);
            var map = new Dictionary<int, string> { { 0, "a" }, { 1, "b" }, { 2, "c" } };
            GotoLoop(map, results);
            GotoTwo(map, results);
            BreakOuter(map, results);
            foreach (var f in results) Console.WriteLine(f());
            Console.WriteLine(used);
        }
    }
}
