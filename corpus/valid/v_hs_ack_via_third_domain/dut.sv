module v_hs_ack_via_third_domain (
    input  logic clk_a,
    input  logic clk_b,
    input  logic clk_c,
    input  logic rst_n,
    input  logic kick_a,
    output logic done_a
);
    logic req_a, ack_a_s1, ack_a_s2;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            req_a <= 1'b0; ack_a_s1 <= 1'b0; ack_a_s2 <= 1'b0; done_a <= 1'b0;
        end else begin
            ack_a_s1 <= ack_c;
            ack_a_s2 <= ack_a_s1;
            if (!req_a && !ack_a_s2 && kick_a) req_a <= 1'b1;
            else if (req_a && ack_a_s2)        req_a <= 1'b0;
            done_a <= req_a & ack_a_s2;
        end
    end

    logic req_b_s1, req_b_s2, fwd_b;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin req_b_s1 <= 1'b0; req_b_s2 <= 1'b0; fwd_b <= 1'b0; end
        else        begin req_b_s1 <= req_a; req_b_s2 <= req_b_s1; fwd_b <= req_b_s2; end
    end

    logic fwd_c_s1, fwd_c_s2, ack_c;
    always_ff @(posedge clk_c or negedge rst_n) begin
        if (!rst_n) begin fwd_c_s1 <= 1'b0; fwd_c_s2 <= 1'b0; ack_c <= 1'b0; end
        else        begin fwd_c_s1 <= fwd_b; fwd_c_s2 <= fwd_c_s1; ack_c <= fwd_c_s2; end
    end
endmodule
