// 逆コンパイルの確かめ（tests/decompile/roundtrip.ps1）の見本: async メソッドを async / await に戻す。
// 逆コンパイルした C# をコンパイルし直して動かし、出力がこのプログラムと同じになることを確かめる。
using System;
using System.Collections.Generic;
using System.Linq;
using System.Threading.Tasks;

namespace Samples
{
    public class Worker
    {
        private int bias = 3;
        private readonly List<string> log = new List<string>();

        // 値を返す Task<T>。2 つの await と、await をまたぐローカル変数。
        public static async Task<int> Add(int a, int b)
        {
            await Task.Delay(1);
            int c = a + b;
            await Task.Yield();
            return c * 2;
        }

        // this とフィールド、ループの中の await、`+=` の左辺の退避（<>7__wrap）。
        public async Task<string> Loop(int n)
        {
            string text = "";
            for (int i = 0; i < n; i++)
            {
                text += await Add(i, bias);
                log.Add(text);
            }
            return text + "/" + log.Count;
        }

        // try / catch / finally の中の await と ConfigureAwait。
        public static async Task Guarded(string path)
        {
            try
            {
                await Task.Delay(1).ConfigureAwait(false);
                Console.WriteLine(path.Length);
            }
            catch (NullReferenceException)
            {
                Console.WriteLine("null");
            }
            finally
            {
                Console.WriteLine("done");
            }
        }

        // 途中の return と、条件の中の await。
        public static async Task<string> Choose(bool early, int value)
        {
            if (early)
            {
                return "early";
            }
            if (await Add(value, 1) > 10)
            {
                return "big";
            }
            return "small";
        }

        // 値を返さない async void（イベントハンドラーの形）。
        public static async void Fire(TaskCompletionSource<int> done)
        {
            await Task.Delay(1);
            done.SetResult(7);
        }

        // 捕まえる変数を持つラムダと、await の結果を引数にする呼び出し。
        public static async Task<int> Captured(int limit)
        {
            int seen = 0;
            Func<int, bool> check = x => x < limit + seen;
            seen = await Add(1, 1);
            return check(5) ? seen : -seen;
        }

        // async のラムダ（捕まえないもの、捕まえるもの）。
        public static async Task<int> Nested(int start)
        {
            Func<Task<int>> constant = async () =>
            {
                await Task.Delay(1);
                return 5;
            };
            Func<int, Task<int>> shifted = async x =>
            {
                await Task.Yield();
                return x + start;
            };
            return await constant() + await shifted(2) + await Task.Run(async () => await Add(start, 1));
        }

        // async のローカル関数（捕まえないものと、捕まえるもの）。
        public static async Task<int> Locals(int start)
        {
            static async Task<int> Twice(int y)
            {
                await Task.Delay(1);
                return y * 2;
            }
            async Task<int> Scaled(int y)
            {
                await Task.Delay(1);
                return y * start;
            }
            return await Twice(3) + await Scaled(4);
        }

        // async のメソッドの中の、構造体の表示用のクラスを ref で受けるローカル関数（構造体は状態機械のフィールド）。
        public static async Task<int> Accumulated(int n)
        {
            int total = 0;
            void Gather(int x)
            {
                total += x * n;
            }
            Gather(1);
            await Task.Delay(1);
            Gather(2);
            return total;
        }

        // デリゲートにする、捕まえる async のローカル関数（表示用のクラスのメソッドになる）。中のラムダは捕まえない。
        public static async Task<int> Delegated(int start)
        {
            int[] values = { start, start + 1 };
            async Task<int> Act()
            {
                await Task.Delay(1);
                return values.Select(v => v * 2).Sum();
            }
            Func<Task<int>> act = Act;
            return await act();
        }

        // 捕まえる変数に入れる値の中に、捕まえないラムダ（使い回すデリゲートの `??` の分岐をまたぐので、表示用のクラスの
        // 写しが 2 通りに分かれる。aweXpect.Testably.Tests の `Act` の形）。
        public static async Task<int> Mocked(int n)
        {
            List<int> values = Enumerable.Range(1, n).Select(x => x * 2).ToList();
            async Task<int> Doubled()
            {
                await Task.Delay(1);
                return values.Sum();
            }
            Func<Task<int>> act = Doubled;
            return await act();
        }

        // 状態機械のフィールドにした変数の、スコープの終わりの片付け（Roslyn が入れる `x = null;`）を消して、using と foreach と
        // ループの中のラムダに戻す。
        public static async Task<string> Cleaned(string[] array, List<string> list)
        {
            string text = "";
            using (var reader = new System.IO.StringReader("ab"))
            {
                await Task.Yield();
                text += reader.ReadToEnd();
            }
            foreach (string a in array)
            {
                await Task.Yield();
                text += a;
            }
            foreach (string b in list)
            {
                await Task.Yield();
                text += b;
            }
            foreach (char c in "xy")
            {
                await Task.Yield();
                text += c;
            }
            // continue のある本体（片付けが、本体の最後の if の中に入る）。
            foreach (string d in list)
            {
                await Task.Yield();
                if (d.Length == 0)
                {
                    continue;
                }
                text += d.Length;
            }
            for (int i = 0; i < 2; i++)
            {
                int captured = i;
                Func<int> get = () => captured * 10;
                await Task.Yield();
                text += get();
            }
            return text;
        }

        // 消してはいけない代入: try の最後の null を finally で読むもの、途中の null のあとで読むもの。
        public static async Task<string> Kept(string start)
        {
            string owned = start;
            try
            {
                await Task.Yield();
                owned = null;
            }
            finally
            {
                if (owned != null)
                {
                    Console.WriteLine("cleanup " + owned);
                }
            }
            string big = start + "!";
            string saved = big;
            big = null;
            await Task.Yield();
            return saved + (big ?? "none");
        }

        // async のラムダの中の変数を、中のラムダが捕まえる（S3Lite の試験の形）。片付けが消えると表示用のクラスを戻すので、
        // 変数の名前を中のラムダと合わせる。
        private static async Task Run(Func<string, Task> body) => await body("x");
        private static async Task<string> Check(Func<Task<string>> get) => await get();

        public static async Task<string> Bucket()
        {
            string result = "";
            await Run(async ct =>
            {
                string bucketName = ct + "b";
                result = await Check(() => Task.FromResult(bucketName + ct));
            });
            return result;
        }

        // キャッシュするラムダを渡す呼び出しの bool の引数（`??` の分岐をまたいで引数が一時変数に逃げる。`true` と書く。S3Lite）。
        private static async Task<string> Exec(int mode, bool flag, Func<int, Task<string>> body) => (flag ? "t" : "f") + await body(mode);

        public static async Task<string> Flagged()
        {
            return await Exec(2, true, async x =>
            {
                await Task.Yield();
                return x.ToString();
            }) + await Exec(3, false, async x =>
            {
                await Task.Yield();
                return x + "!";
            });
        }

#if NET
        // 値型の列挙できるもの（列挙子を兼ねる `JsonElement.ObjectEnumerator`）の foreach。GetEnumerator はアドレスを通して呼ぶ
        // （`foreach (… in ref x)` と書かない。SocialTennis の形）。
        public static async Task<string> Properties(string json)
        {
            string names = "";
            using (var document = System.Text.Json.JsonDocument.Parse(json))
            {
                foreach (var property in document.RootElement.EnumerateObject())
                {
                    await Task.Yield();
                    foreach (var inner in property.Value.EnumerateObject())
                    {
                        await Task.Yield();
                        names += property.Name + "." + inner.Name + ";";
                    }
                }
            }
            return names;
        }

        // await using と、await を含む catch の変数（巻き上がる。catch の変数の名前と重ねない。Kontent.Statiq の形）。
        public static async Task<string> Parsed(string text)
        {
            try
            {
                await using (var stream = new System.IO.MemoryStream(new byte[] { 1, 2 }))
                {
                    await Task.Yield();
                    if (text == null)
                    {
                        throw new InvalidOperationException("none");
                    }
                    return text + stream.Length;
                }
            }
            catch (Exception ex)
            {
                await Task.Yield();
                return ex.Message;
            }
        }
#endif

#if NET
        // ValueTask と ValueTask<T>（.NET だけ）。
        public static async ValueTask<int> Twice(int value)
        {
            await Task.Delay(1);
            return value * 2;
        }
#endif
    }

    public static class Program
    {
        public static async Task<int> Main()
        {
            Console.WriteLine(await Worker.Add(1, 2));
            Console.WriteLine(await new Worker().Loop(3));
            await Worker.Guarded(null);
            await Worker.Guarded("abc");
            Console.WriteLine(await Worker.Choose(true, 0) + await Worker.Choose(false, 20) + await Worker.Choose(false, 1));
            var done = new TaskCompletionSource<int>();
            Worker.Fire(done);
            Console.WriteLine(await done.Task);
            Console.WriteLine(await Worker.Captured(3));
            Console.WriteLine(await Worker.Nested(4));
            Console.WriteLine(await Worker.Locals(5));
            Console.WriteLine(await Worker.Delegated(5));
            Console.WriteLine(await Worker.Accumulated(3));
            Console.WriteLine(await Worker.Mocked(3));
            Console.WriteLine(await Worker.Cleaned(new[] { "1", "2" }, new List<string> { "3" }));
            Console.WriteLine(await Worker.Kept("k"));
            Console.WriteLine(await Worker.Bucket());
            Console.WriteLine(await Worker.Flagged());
#if NET
            Console.WriteLine(await Worker.Parsed("p") + await Worker.Parsed(null));
            Console.WriteLine(await Worker.Properties("{\"a\":{\"b\":1,\"c\":2},\"d\":{\"e\":3}}"));
#endif
#if NET
            Console.WriteLine(await Worker.Twice(21));
#endif
            return 0;
        }
    }
}
