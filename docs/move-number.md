# Move your phone number

Keep the number your customers know, and use it in HighWest through your own Twilio account. Until the number moves, texts and calls stay with the old system.

> **This is a real move.** Afterwards the old system can't text or call from the number. You need HighWest 0.3.0 or newer.

**You need**

- An admin account in HighWest, at an `https` address other people can open.
- An ordinary US or Canadian number. HighWest can't text from toll-free numbers, such as 888.
- A paid [Twilio](https://www.twilio.com/) account. A trial account can't register for US texting.
- Your business details: legal name, address and tax number (EIN).
- A working website with a privacy policy and terms.

**How long it takes:** the registration can take days or weeks. After that, GoHighLevel says the move itself takes about 1 to 2 business days once they have every detail.

## 1. Register for US texting

US phone companies block texts from businesses that aren't registered. Twilio calls it A2P 10DLC. Your old registration does **not** come along with the number.

1. In Twilio, buy one low-cost local number. You need a number in the account to register.
2. Follow [Twilio's registration steps](https://www.twilio.com/docs/messaging/compliance/a2p-10dlc/quickstart). They cover your business, then what you text about.
3. Say how people agree to get your texts, and give two to five example messages.
4. Wait until Twilio says the campaign is approved.

Twilio charges for the registration, once and then each month.

**Don't ask for the move before this is approved.** Otherwise your number may arrive and be unable to text.

## 2. Save what stays behind

Call recordings and voicemails don't move with the number. Download the ones you want to keep. [Move your contacts and recent messages](guide.md#moving-an-account-in) separately.

## 3. Ask for the move

GoHighLevel's support team moves the number. You don't ask Twilio for anything.

1. In HighWest, go to **Settings**, then **Texts**, and press **Move a number**.
2. Fill in:

   | Box | Where to find it |
   |---|---|
   | Your Twilio Account SID | On the front page of the Twilio Console. It starts with `AC` |
   | Location ID | In GoHighLevel: **Settings**, then **Business Profile** |
   | Numbers to move | Your number, like +1 415 555 0123 |
   | Preferred time | A quiet time, with your time zone |

3. Press **Write the message**, then **Copy**.
4. Send it to GoHighLevel support. If you got your account from an agency, ask the agency first.

> **Never send anyone your Twilio Auth Token.** The move doesn't need it.

**Until they say it is finished**, don't delete or release the number, and don't close the old account. You could lose the number.

## 4. Connect the number

1. In Twilio, check that the number is in your list of phone numbers.
2. Add it to the Messaging Service your approved campaign uses.
3. In HighWest, go to **Settings**, then **Texts**, and choose **Twilio**.
4. Paste your Account SID and Auth Token. They are on the front page of the Twilio Console.
5. Press **Find numbers**, pick your number, and press **Connect texts**.

## 5. Test it

Use your own phone. Do these in order:

1. In HighWest, open **Setup check** and send yourself a test text.
2. Reply. Your reply should be in **Conversations**.
3. Call the number. Check that it rings where you want.
4. Text **STOP**. HighWest should show that you opted out.
5. Text **START** to be able to get texts again.

Then look in the old system for anything that arrived during the move. Only now is it safe to close the old account.

## If something goes wrong

- **The texts don't arrive.** Check in Twilio that the campaign is approved and that your number is in its Messaging Service.
- **Replies don't show up.** In **Settings**, then **Texts**, open **Addresses for your provider** and check that Twilio has the same address for incoming texts.
- **The number isn't in Twilio yet.** Ask GoHighLevel support. Don't release it to try again.

Coming from a phone company, or moving to Telnyx? **Move a number** in HighWest has those steps too.
