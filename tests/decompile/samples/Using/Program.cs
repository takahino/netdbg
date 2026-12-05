// 別アセンブリの型の using（StringWriter）は using に戻す。コンパイラは finally で
// null のとき Dispose を飛ばす。列挙子の foreach は using にしない。インターフェイスの列挙子の foreach も foreach に戻す。
using System;
using System.Collections.Generic;
using System.IO;
using System.Runtime.CompilerServices;

namespace Samples
{
    public static class Program
    {
        [MethodImpl(MethodImplOptions.NoInlining)]
        private static string Quoted()
        {
            using (StringWriter writer = new StringWriter())
            {
                writer.Write("ok");
                return writer.ToString();
            }
        }

        [MethodImpl(MethodImplOptions.NoInlining)]
        private static StringWriter Open()
        {
            return new StringWriter();
        }

        [MethodImpl(MethodImplOptions.NoInlining)]
        private static string FromCall()
        {
            using (StringWriter writer = Open())
            {
                writer.Write("call");
                return writer.ToString();
            }
        }

        [MethodImpl(MethodImplOptions.NoInlining)]
        private static int Sum(List<int> list)
        {
            int total = 0;
            foreach (int item in list)
            {
                total += item;
            }
            return total;
        }

        // foreach にできない、インターフェイスの列挙子の using（`Current` を 2 度読む）。using に戻す。
        [MethodImpl(MethodImplOptions.NoInlining)]
        private static int Squares(IEnumerable<int> values)
        {
            int total = 0;
            using IEnumerator<int> e = values.GetEnumerator();
            while (e.MoveNext())
            {
                total += e.Current * e.Current;
            }
            return total;
        }

        // インターフェイスの列挙子（IEnumerator<int>）。コンパイラは finally で null のとき Dispose を飛ばす。
        [MethodImpl(MethodImplOptions.NoInlining)]
        private static int Count(IEnumerable<int> values)
        {
            int count = 0;
            foreach (int value in values)
            {
                count += value > 1 ? 1 : 0;
            }
            return count;
        }

        public static int Main()
        {
            Console.WriteLine(Quoted());
            Console.WriteLine(FromCall());
            Console.WriteLine(Sum(new List<int> { 1, 2, 3 }));
            Console.WriteLine(Count(new[] { 1, 2, 3 }));
            Console.WriteLine(Squares(new[] { 1, 2, 3 }));
            return 0;
        }
    }
}
