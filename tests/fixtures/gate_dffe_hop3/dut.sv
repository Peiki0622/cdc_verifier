module gate_dffe_hop3 (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       en,
    input  logic       gate_en,
    output logic [1:0] bad_out
);
    genvar g;
    generate
        for (g = 0; g < 2; g = g + 1) begin : gen_ch
            logic [1:0] bin_q, p2_q, p1_q, lane_q;
            wire [1:0] src3_q;
            (* keep = "true" *) logic s1_a, s2_a, s1_b, s2_b;
            logic reconv_q;
            wire [1:0] bin_nxt = bin_q + {1'b0, en && gate_en};
            wire [1:0] d_in = (g == 0) ? ((bin_nxt >> 1) ^ bin_nxt) : ~src3_q;
            $_DFFE_PN0P_ u_g0 (.C(clk_a), .R(rst_n), .E(gate_en), .D(d_in[0]), .Q(src3_q[0]));
            $_DFFE_PN0P_ u_g1 (.C(clk_a), .R(rst_n), .E(gate_en), .D(d_in[1]), .Q(src3_q[1]));
            always_ff @(posedge clk_a or negedge rst_n) begin
                if (!rst_n) begin
                    bin_q <= 2'd0; p2_q <= 2'd0; p1_q <= 2'd0; lane_q <= 2'd0;
                end else begin
                    bin_q  <= bin_nxt;
                    p2_q   <= src3_q;
                    p1_q   <= p2_q;
                    lane_q <= p1_q;
                end
            end
            always_ff @(posedge clk_b or negedge rst_n) begin
                if (!rst_n) begin
                    s1_a <= 1'b0; s2_a <= 1'b0; s1_b <= 1'b0; s2_b <= 1'b0; reconv_q <= 1'b0;
                end else begin
                    s1_a <= lane_q[0]; s2_a <= s1_a;
                    s1_b <= lane_q[1]; s2_b <= s1_b;
                    reconv_q <= s2_a ^ s2_b;
                end
            end
            assign bad_out[g] = reconv_q;
        end
    endgenerate
endmodule
