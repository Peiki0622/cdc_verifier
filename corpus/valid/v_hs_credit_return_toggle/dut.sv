module v_hs_credit_return_toggle (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic send_tok,
    input  logic consume_tok,
    output logic [2:0] cred_a,
    output logic [2:0] pend_b
);
    logic send_tog_a, ret_s1, ret_s2, ret_dly;
    wire  ret_pulse_a = ret_s2 ^ ret_dly;
    wire  do_send     = send_tok && (cred_a != 3'd0);

    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            send_tog_a <= 1'b0;
            ret_s1     <= 1'b0;
            ret_s2     <= 1'b0;
            ret_dly    <= 1'b0;
            cred_a     <= 3'd4;
        end else begin
            ret_s1  <= ret_tog_b;
            ret_s2  <= ret_s1;
            ret_dly <= ret_s2;
            if (do_send) send_tog_a <= ~send_tog_a;
            cred_a <= cred_a - {2'd0, do_send} + {2'd0, ret_pulse_a};
        end
    end

    logic send_s1, send_s2, send_dly, ret_tog_b;
    wire  arr_pulse_b = send_s2 ^ send_dly;
    wire  do_consume  = consume_tok && (pend_b != 3'd0);

    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            send_s1   <= 1'b0;
            send_s2   <= 1'b0;
            send_dly  <= 1'b0;
            ret_tog_b <= 1'b0;
            pend_b    <= 3'd0;
        end else begin
            send_s1  <= send_tog_a;
            send_s2  <= send_s1;
            send_dly <= send_s2;
            if (do_consume) ret_tog_b <= ~ret_tog_b;
            pend_b <= pend_b + {2'd0, arr_pulse_b} - {2'd0, do_consume};
        end
    end
endmodule
